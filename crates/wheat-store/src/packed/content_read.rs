//! A selected record source can outlive catalog selection. File ranges are
//! immutable once published; a held descriptor survives a rename or unlink.
//!
//! Selection only binds bounded descriptors: ranges of one shared handle and
//! handles to already decompressed blocks. Reading, decompressing, applying
//! delta links and hashing happen in `read`, which needs no catalog authority.

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use wheat_core::SegmentIndexEntry;

use super::segment::{CONTENT_NAMESPACE, SegmentError, VerifiedPayload, verify_logical};
use crate::{
    codec::{self, Codec},
    delta,
};

/// Positioned access must not move the cursor of the catalog's shared handle.
/// Non-Unix targets use the serialized caller's cursor when taking the range,
/// then still decode and hash its bytes outside the catalog lock.
pub(super) enum ContentRange {
    #[cfg(unix)]
    File {
        file: Arc<File>,
        offset: u64,
        length: usize,
    },
    #[cfg(not(unix))]
    Bytes(Vec<u8>),
}

impl ContentRange {
    pub(super) fn select(
        file: &mut File,
        held: &mut Option<Arc<File>>,
        offset: u64,
        length: u64,
    ) -> io::Result<Self> {
        let length = usize::try_from(length)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "content range length"))?;
        #[cfg(unix)]
        {
            let handle = match held {
                Some(handle) => handle,
                None => held.insert(Arc::new(file.try_clone()?)),
            };
            Ok(Self::File {
                file: Arc::clone(handle),
                offset,
                length,
            })
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let _ = held;
            let mut bytes = vec![0; length];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut bytes)?;
            Ok(Self::Bytes(bytes))
        }
    }

    /// Binds a range of a handle its reader already shares: selecting never
    /// opens a second descriptor for the same sealed file.
    pub(super) fn shared(file: &Arc<File>, offset: u64, length: u64) -> io::Result<Self> {
        let length = usize::try_from(length)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "record range length"))?;
        #[cfg(unix)]
        {
            Ok(Self::File {
                file: Arc::clone(file),
                offset,
                length,
            })
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut bytes = vec![0; length];
            let mut file: &File = file;
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut bytes)?;
            Ok(Self::Bytes(bytes))
        }
    }

    pub(super) fn read(self) -> io::Result<Vec<u8>> {
        match self {
            #[cfg(unix)]
            Self::File {
                file,
                offset,
                length,
            } => {
                use std::os::unix::fs::FileExt;
                let mut bytes = vec![0; length];
                file.read_exact_at(&mut bytes, offset)?;
                Ok(bytes)
            }
            #[cfg(not(unix))]
            Self::Bytes(bytes) => Ok(bytes),
        }
    }
}

pub(super) struct SelectedSegmentContent {
    entry: SegmentIndexEntry,
    range: ContentRange,
}

impl SelectedSegmentContent {
    pub(super) fn new(
        entry: &SegmentIndexEntry,
        file: &mut File,
        held: &mut Option<Arc<File>>,
    ) -> Result<Self, SegmentError> {
        Self::check(entry)?;
        Ok(Self {
            range: ContentRange::select(file, held, entry.offset, entry.stored_length)?,
            entry: entry.clone(),
        })
    }

    /// As [`Self::new`], over a sealed reader's shared handle.
    pub(super) fn shared(
        entry: &SegmentIndexEntry,
        file: &Arc<File>,
    ) -> Result<Self, SegmentError> {
        Self::check(entry)?;
        Ok(Self {
            range: ContentRange::shared(file, entry.offset, entry.stored_length)?,
            entry: entry.clone(),
        })
    }

    fn check(entry: &SegmentIndexEntry) -> Result<(), SegmentError> {
        if entry.namespace != CONTENT_NAMESPACE || entry.delta_base.is_some() {
            return Err(SegmentError::Format("not a whole segment content record"));
        }
        // Content is never block-compressed. Its whole bytes are stored
        // independently of other entries in this segment.
        if !matches!(Codec::from_byte(entry.codec)?, Codec::Raw | Codec::Zstd) {
            return Err(SegmentError::Format("invalid segment content codec"));
        }
        Ok(())
    }

    pub(super) fn read(self) -> Result<VerifiedPayload, SegmentError> {
        let stored = self.range.read()?;
        let bytes = codec::decode(
            Codec::from_byte(self.entry.codec)?,
            stored,
            self.entry.logical_length,
            codec::HARD_LOGICAL_RECORD_BYTES,
        )?;
        verify_logical(&self.entry, bytes)
    }
}

/// Decompressed blocks of one sealed reader, keyed by physical offset and
/// shared with the selections taken from it. A selection that misses fills the
/// cache after it decompresses outside the catalog, so records sharing a block
/// decompress it once however many windows select them.
///
/// The lock is a leaf: it covers map updates only, never a read or a decode.
/// Eviction is FIFO and bounds what the cache retains. A selection keeps the
/// block it holds alive past eviction, so resident bytes are at most the budget
/// plus one block per selection in flight.
pub(super) struct BlockCache {
    budget: usize,
    state: Mutex<BlockCacheState>,
}

#[derive(Default)]
struct BlockCacheState {
    blocks: HashMap<u64, Arc<Vec<u8>>>,
    order: VecDeque<u64>,
    bytes: usize,
}

impl BlockCache {
    pub(super) fn new(budget: usize) -> Self {
        Self {
            budget,
            state: Mutex::default(),
        }
    }

    // No update below can panic part-way, so a poisoned state is still whole.
    fn state(&self) -> MutexGuard<'_, BlockCacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(&self, offset: u64) -> Option<Arc<Vec<u8>>> {
        self.state().blocks.get(&offset).cloned()
    }

    /// Caches `block`, or returns the copy a concurrent reader cached first.
    pub(super) fn insert(&self, offset: u64, block: Vec<u8>) -> Arc<Vec<u8>> {
        let mut state = self.state();
        if let Some(present) = state.blocks.get(&offset) {
            return Arc::clone(present);
        }
        let block = Arc::new(block);
        while state.bytes.saturating_add(block.len()) > self.budget {
            let Some(evicted_offset) = state.order.pop_front() else {
                break;
            };
            if let Some(evicted) = state.blocks.remove(&evicted_offset) {
                state.bytes -= evicted.len();
            }
        }
        state.bytes += block.len();
        state.order.push_back(offset);
        state.blocks.insert(offset, Arc::clone(&block));
        block
    }

    pub(super) fn clear(&self) {
        let mut state = self.state();
        state.blocks.clear();
        state.order.clear();
        state.bytes = 0;
    }

    /// Cached blocks, eviction-queue entries, accounted bytes, and bytes held.
    #[cfg(test)]
    pub(super) fn test_usage(&self) -> (usize, usize, usize, usize) {
        let state = self.state();
        (
            state.blocks.len(),
            state.order.len(),
            state.bytes,
            state.blocks.values().map(|block| block.len()).sum(),
        )
    }
}

/// A whole record inside a block-compressed run of small records.
pub(super) struct SelectedBlockRecord {
    pub(super) cache: Arc<BlockCache>,
    pub(super) block_offset: u64,
    /// The block's authenticated aggregate logical size.
    pub(super) block_logical_length: usize,
    pub(super) within_block_offset: usize,
    pub(super) logical_length: usize,
    pub(super) source: BlockSource,
}

pub(super) enum BlockSource {
    /// Already decompressed when the record was selected.
    Warm(Arc<Vec<u8>>),
    /// The compressed block, to decompress and cache when read.
    Cold(ContentRange),
}

impl SelectedBlockRecord {
    fn read(self) -> Result<Vec<u8>, SegmentError> {
        let block = match self.source {
            BlockSource::Warm(block) => block,
            BlockSource::Cold(range) => {
                let compressed = read_stored(range)?;
                let block = codec::decode_block(&compressed, self.block_logical_length)?;
                self.cache.insert(self.block_offset, block)
            }
        };
        let end = self
            .within_block_offset
            .checked_add(self.logical_length)
            .ok_or(SegmentError::Format("block record overflows"))?;
        if end > block.len() {
            return Err(SegmentError::Format(
                "block record exceeds decompressed block",
            ));
        }
        Ok(block[self.within_block_offset..end].to_vec())
    }
}

/// The whole record a selection starts from: the record itself, or the bottom
/// of its delta chain.
pub(super) enum SelectedWhole {
    Record {
        codec: u8,
        logical_length: u64,
        range: ContentRange,
    },
    Block(SelectedBlockRecord),
}

impl SelectedWhole {
    /// Logical bytes, unverified.
    fn read(self) -> Result<Vec<u8>, SegmentError> {
        match self {
            Self::Record {
                codec,
                logical_length,
                range,
            } => {
                let max = usize::try_from(logical_length).map_err(|_| SegmentError::ReadLimit {
                    minimum: usize::MAX,
                })?;
                let codec = Codec::from_byte(codec)?;
                if codec.is_delta() || codec == Codec::ZstdBlock {
                    return Err(SegmentError::Format("not a whole stored record"));
                }
                Ok(codec::decode(
                    codec,
                    read_stored(range)?,
                    logical_length,
                    max,
                )?)
            }
            Self::Block(block) => block.read(),
        }
    }
}

/// One delta link above a selection's whole record.
pub(super) struct SelectedLink {
    pub(super) codec: u8,
    pub(super) logical_length: u64,
    pub(super) range: ContentRange,
}

/// A segment record bound to the physical sources that rebuild it: one whole
/// record and the delta links above it, bottom first. The index that selected
/// it bounds the chain at `SEGMENT_MAX_DELTA_DEPTH` links, all in the same
/// file, so the descriptors share one handle.
pub(super) struct SelectedSegmentRecord {
    entry: SegmentIndexEntry,
    bottom: SelectedWhole,
    links: Vec<SelectedLink>,
}

impl SelectedSegmentRecord {
    pub(super) fn new(
        entry: SegmentIndexEntry,
        bottom: SelectedWhole,
        links: Vec<SelectedLink>,
    ) -> Self {
        Self {
            entry,
            bottom,
            links,
        }
    }

    /// A record stored whole and alone at `range`, as every active-log record is.
    pub(super) fn whole(
        entry: &SegmentIndexEntry,
        range: ContentRange,
    ) -> Result<Self, SegmentError> {
        let codec = Codec::from_byte(entry.codec)?;
        if entry.delta_base.is_some() || codec.is_delta() || codec == Codec::ZstdBlock {
            return Err(SegmentError::Format("not a whole stored record"));
        }
        Ok(Self {
            bottom: SelectedWhole::Record {
                codec: entry.codec,
                logical_length: entry.logical_length,
                range,
            },
            entry: entry.clone(),
            links: Vec::new(),
        })
    }

    /// Reads, decodes and rebuilds the record, then checks it is the record its
    /// index entry names. Each patch is bounded by, and must produce exactly,
    /// its link's authenticated logical length.
    pub(super) fn read(self) -> Result<VerifiedPayload, SegmentError> {
        let mut bytes = self.bottom.read()?;
        for link in self.links {
            let target_length =
                usize::try_from(link.logical_length).map_err(|_| SegmentError::ReadLimit {
                    minimum: usize::MAX,
                })?;
            let patch = codec::decode_segment_delta_patch(
                Codec::from_byte(link.codec)?,
                read_stored(link.range)?,
                link.logical_length,
            )?;
            bytes = delta::apply_delta(&bytes, &patch, target_length, target_length)?;
        }
        verify_logical(&self.entry, bytes)
    }
}

fn read_stored(range: ContentRange) -> Result<Vec<u8>, SegmentError> {
    let bytes = range.read()?;
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    super::trace::test_content_reads::observe(
        super::trace::test_content_reads::ReadWork::SegmentRangeRead,
    );
    Ok(bytes)
}
