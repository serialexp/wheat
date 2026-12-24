//! Immutable, self-authenticating local packed segments.
//!
//! The physical records are the canonical BinSchema records exported by
//! `wheat_core`: prefix, payload bytes, sorted index pages, page directory, and
//! footer. The footer's body digest covers every byte before the footer.

use std::path::Path;
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    sync::Arc,
};

use tempfile::NamedTempFile;
use thiserror::Error;
use wheat_core::encode_segment_prefix;
use wheat_core::{
    CanonicalObjectError, ContentId, ObjectId, SEGMENT_DELTA_INDEX_ENTRY_ENCODED_SIZE,
    SEGMENT_FOOTER_ENCODED_SIZE, SEGMENT_INDEX_ENTRY_ENCODED_SIZE, SEGMENT_MAX_DELTA_DEPTH,
    SEGMENT_NAMESPACE_CONTENT, SEGMENT_NAMESPACE_METADATA, SEGMENT_PREFIX_ENCODED_SIZE,
    SegmentDirectory, SegmentDirectoryEntry, SegmentFooter, SegmentId, SegmentIndexEntry,
    SegmentIndexKey, SegmentIndexPage, SegmentRecordError, VerifiedContent,
    decode_segment_directory, decode_segment_footer, decode_segment_index_page,
    decode_segment_prefix, encode_segment_directory, encode_segment_footer,
    encode_segment_index_page, validate_canonical_object,
};

use super::content_read::{
    BlockCache, BlockSource, ContentRange, SelectedBlockRecord, SelectedLink,
    SelectedSegmentRecord, SelectedWhole,
};
use crate::codec::{self, Codec, PhysicalPayload};
use crate::{Durability, delta, directory_fs::PrivateDirectory};
use crate::{ObjectKind, ObjectStoreError};

const _: () = assert!(
    SEGMENT_MAX_DELTA_DEPTH as usize == crate::content_store::MAX_DELTA_CHAIN_DEPTH,
    "metadata and content delta chains share one depth limit"
);

/// Hard decode/allocation ceiling for a V1 segment. Active packs seal in this
/// same format, so readers must accept the active-pack policy bounds.
pub(crate) const MAX_SEGMENT_ENTRIES: usize = 1_000_000;
pub(crate) const MAX_SEGMENT_PAYLOAD_BYTES: u64 = 128 * 1024 * 1024;
pub(crate) const MAX_SEGMENT_TAIL_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_INDEX_PAGE_ENTRIES: usize = 128;
pub(crate) const METADATA_NAMESPACE: u8 = SEGMENT_NAMESPACE_METADATA;
pub(crate) const CONTENT_NAMESPACE: u8 = SEGMENT_NAMESPACE_CONTENT;

const HASH_BUFFER_SIZE: usize = 64 * 1024;
const PREFIX_LEN: u64 = SEGMENT_PREFIX_ENCODED_SIZE as u64;
const FOOTER_LEN: u64 = SEGMENT_FOOTER_ENCODED_SIZE as u64;
/// At most four maximum-size decompressed blocks remain resident per reader.
const BLOCK_CACHE_BUDGET_BYTES: usize = 4 * codec::MAX_BLOCK_LOGICAL_BYTES;

#[derive(Clone, Copy, Debug)]
pub(crate) struct SegmentRecord<'a> {
    pub namespace: u8,
    pub kind: u16,
    pub digest: [u8; 32],
    pub bytes: &'a [u8],
}

/// A record whose digest is known to address its bytes, and whose metadata bytes are
/// known to be a canonical object of its kind. [`Self::check`] makes one by checking
/// a record; [`Self::content`] and [`Self::object`] make one from content verified
/// already or an object checked as it is made. Preparing and appending it checks
/// nothing again.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CheckedRecord<'a>(SegmentRecord<'a>);

impl<'a> CheckedRecord<'a> {
    pub(crate) fn check(record: SegmentRecord<'a>) -> Result<Self, SegmentError> {
        validate_record(record)?;
        Ok(Self(record))
    }

    pub(crate) fn content(content: VerifiedContent<&'a [u8]>) -> Self {
        Self(SegmentRecord {
            namespace: CONTENT_NAMESPACE,
            kind: 0,
            digest: *content.id().as_bytes(),
            bytes: content.into_inner(),
        })
    }

    /// Checks that `bytes` are a canonical object addressed by `id`.
    pub(crate) fn object(id: ObjectId, bytes: &'a [u8]) -> Result<Self, ObjectStoreError> {
        let kind: ObjectKind = validate_canonical_object(bytes)?.into();
        let actual = ObjectId::of_canonical_bytes(bytes);
        if actual != id {
            return Err(ObjectStoreError::Corrupt {
                expected: id,
                actual,
            });
        }
        Ok(Self(SegmentRecord {
            namespace: METADATA_NAMESPACE,
            kind: kind as u16,
            digest: *id.as_bytes(),
            bytes,
        }))
    }

    /// `record` taken as checked without checking it, for tests of what the catalog
    /// does with a record no checked one could be.
    #[cfg(test)]
    pub(crate) fn unchecked(record: SegmentRecord<'a>) -> Self {
        Self(record)
    }

    pub(crate) fn record(&self) -> SegmentRecord<'a> {
        self.0
    }
}

impl<'a> std::ops::Deref for CheckedRecord<'a> {
    type Target = SegmentRecord<'a>;

    fn deref(&self) -> &SegmentRecord<'a> {
        &self.0
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedSegmentRecord<'a> {
    pub logical: SegmentRecord<'a>,
    pub physical: PhysicalPayload,
}

impl PreparedSegmentRecord<'_> {
    pub(crate) fn stored_length(&self) -> u64 {
        self.physical.bytes.len() as u64
    }
}

/// A metadata record encoded as a git delta patch against another metadata
/// record that must already be in the same segment builder.
#[derive(Clone, Debug)]
pub(crate) struct PreparedSegmentDelta<'a> {
    pub logical: SegmentRecord<'a>,
    pub base: [u8; 32],
    pub physical: PhysicalPayload,
}

impl PreparedSegmentDelta<'_> {
    /// Physical bytes this record adds beyond a whole record: the payload plus
    /// the base digest carried by its index entry.
    pub(crate) fn physical_cost(&self) -> u64 {
        (self.physical.bytes.len()
            + (SEGMENT_DELTA_INDEX_ENTRY_ENCODED_SIZE - SEGMENT_INDEX_ENTRY_ENCODED_SIZE))
            as u64
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SegmentMetadata {
    pub object_count: u64,
    pub payload_bytes: u64,
    pub total_length: u64,
    pub index_start: u64,
    pub directory_offset: u64,
    pub directory_length: u64,
}

#[derive(Debug)]
pub(crate) struct SealedSegment {
    pub file: SegmentTemporary,
    pub id: SegmentId,
    pub metadata: SegmentMetadata,
}

#[derive(Debug)]
pub(crate) enum SegmentTemporary {
    Scratch(NamedTempFile),
    Held(HeldTemporary),
}

#[derive(Debug)]
pub(crate) struct HeldTemporary {
    directory: Arc<PrivateDirectory>,
    name: [u8; 10],
    file: File,
}

impl Drop for HeldTemporary {
    fn drop(&mut self) {
        if self.name[0] != 0 {
            let _ = self
                .directory
                .unlink(super::catalog::temporary_leaf(&self.name));
        }
    }
}

impl SegmentTemporary {
    fn as_file_mut(&mut self) -> &mut File {
        match self {
            Self::Scratch(file) => file.as_file_mut(),
            Self::Held(held) => &mut held.file,
        }
    }

    pub(crate) fn reopen(&self) -> io::Result<File> {
        match self {
            Self::Scratch(file) => file.reopen(),
            Self::Held(held) => held
                .directory
                .read_file(super::catalog::temporary_leaf(&held.name)),
        }
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn persist(self, path: impl AsRef<Path>) -> io::Result<()> {
        match self {
            Self::Scratch(file) => file.persist(path).map(|_| ()).map_err(|e| e.error),
            Self::Held(_) => unreachable!("catalog stages install relative to their directory"),
        }
    }

    pub(super) fn install(
        self,
        name: &OsStr,
        durability: Durability,
        retry: bool,
    ) -> io::Result<File> {
        let Self::Held(mut held) = self else {
            unreachable!("packed publication requires a held temporary");
        };
        durability.sync_file(&held.file)?;
        match held
            .directory
            .install(super::catalog::temporary_leaf(&held.name), name)
        {
            Ok(()) => held.name[0] = 0,
            Err(error) if retry && error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
        held.directory.read_file(name)
    }
}

#[derive(Debug, Error)]
pub(crate) enum SegmentError {
    #[error("segment I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("segment record failed: {0}")]
    Record(#[from] SegmentRecordError),
    #[error("segment exceeds the {MAX_SEGMENT_ENTRIES} object limit")]
    TooManyEntries,
    #[error("segment exceeds the {MAX_SEGMENT_PAYLOAD_BYTES} byte payload limit")]
    TooLarge,
    #[error("segment record is at least {minimum} bytes, exceeding the read limit")]
    ReadLimit { minimum: usize },
    #[error("duplicate segment key")]
    DuplicateKey,
    #[error("invalid or unsupported segment format: {0}")]
    Format(&'static str),
    #[error("segment body digest does not match its footer")]
    BodyDigest,
    #[error("index page digest does not match its directory entry")]
    PageDigest,
    #[error("stored object digest does not match its index key")]
    ObjectDigest,
    #[error("metadata kind does not match the canonical object")]
    WrongKind,
    #[error("canonical metadata object failed validation: {0}")]
    Canonical(#[from] CanonicalObjectError),
    #[error("segment payload codec failed: {0}")]
    Codec(#[from] codec::CodecError),
    #[error("segment delta patch failed: {0}")]
    Delta(#[from] delta::DeltaError),
}

pub(super) fn key(entry: &SegmentIndexEntry) -> (u8, [u8; 32]) {
    (entry.namespace, entry.digest)
}

pub(crate) fn prepare_record(
    record: CheckedRecord<'_>,
) -> Result<PreparedSegmentRecord<'_>, SegmentError> {
    let record = record.record();
    Ok(PreparedSegmentRecord {
        logical: record,
        physical: codec::prepare(record.bytes)?,
    })
}

/// Encodes a metadata `record` as a delta against `base_bytes` (the logical
/// bytes of metadata record `base`). Returns `None` when no patch fits under
/// the target's own size. The patch is applied back before it is accepted, so a
/// written delta always reproduces the exact target bytes.
pub(crate) fn prepare_delta_record<'a>(
    record: CheckedRecord<'a>,
    base: [u8; 32],
    base_bytes: &[u8],
) -> Result<Option<PreparedSegmentDelta<'a>>, SegmentError> {
    let record = record.record();
    if record.namespace != METADATA_NAMESPACE || base == record.digest {
        return Err(SegmentError::Format(
            "delta records are metadata with another base",
        ));
    }
    let Some(patch) = delta::compute_delta(base_bytes, record.bytes) else {
        return Ok(None);
    };
    let rebuilt = delta::apply_delta(base_bytes, &patch, record.bytes.len(), record.bytes.len())?;
    if rebuilt != record.bytes {
        return Err(SegmentError::Format(
            "delta patch does not reproduce its target",
        ));
    }
    Ok(Some(PreparedSegmentDelta {
        logical: record,
        base,
        physical: codec::prepare_segment_delta(record.bytes.len(), &patch)?,
    }))
}

fn directory_key(entry: &SegmentDirectoryEntry) -> (u8, [u8; 32]) {
    (entry.first_key.namespace, entry.first_key.digest)
}

pub(super) fn validate_record(record: SegmentRecord<'_>) -> Result<(), SegmentError> {
    match record.namespace {
        CONTENT_NAMESPACE if record.kind == 0 => {
            if ContentId::of(record.bytes).as_bytes() != &record.digest {
                return Err(SegmentError::ObjectDigest);
            }
        }
        METADATA_NAMESPACE => {
            let expected = SegmentIndexEntry::canonical_kind(record.kind)
                .ok_or(SegmentError::Format("namespace/kind"))?;
            let actual = validate_canonical_object(record.bytes)?;
            if actual != expected {
                return Err(SegmentError::WrongKind);
            }
            if ObjectId::of_canonical_bytes(record.bytes).as_bytes() != &record.digest {
                return Err(SegmentError::ObjectDigest);
            }
        }
        _ => return Err(SegmentError::Format("namespace/kind")),
    }
    Ok(())
}

/// Exact physical size of a V1 segment with the supplied payload and entry
/// counts; `delta_entries` of the `entry_count` entries carry a base digest.
pub(crate) fn projected_total_length(
    entry_count: usize,
    delta_entries: usize,
    payload_bytes: u64,
) -> Result<u64, SegmentError> {
    if delta_entries > entry_count {
        return Err(SegmentError::Format("more delta entries than entries"));
    }
    if entry_count > MAX_SEGMENT_ENTRIES {
        return Err(SegmentError::TooManyEntries);
    }
    if payload_bytes > MAX_SEGMENT_PAYLOAD_BYTES {
        return Err(SegmentError::TooLarge);
    }
    let count = u64::try_from(entry_count).map_err(|_| SegmentError::TooManyEntries)?;
    let pages = u64::try_from(entry_count.div_ceil(MAX_INDEX_PAGE_ENTRIES))
        .map_err(|_| SegmentError::TooManyEntries)?;
    // Both page and directory records have a four-byte count prefix.
    let deltas = u64::try_from(delta_entries).map_err(|_| SegmentError::TooManyEntries)?;
    let page_bytes = count
        .checked_mul(SEGMENT_INDEX_ENTRY_ENCODED_SIZE as u64)
        .and_then(|n| {
            n.checked_add(
                deltas
                    * (SEGMENT_DELTA_INDEX_ENTRY_ENCODED_SIZE - SEGMENT_INDEX_ENTRY_ENCODED_SIZE)
                        as u64,
            )
        })
        .and_then(|n| n.checked_add(pages * 4));
    let directory_bytes = pages.checked_mul(81).and_then(|n| n.checked_add(4));
    let tail_bytes = page_bytes
        .and_then(|pages| directory_bytes.and_then(|directory| pages.checked_add(directory)))
        .and_then(|n| n.checked_add(FOOTER_LEN))
        .ok_or(SegmentError::TooLarge)?;
    if tail_bytes > MAX_SEGMENT_TAIL_BYTES {
        return Err(SegmentError::TooLarge);
    }
    PREFIX_LEN
        .checked_add(payload_bytes)
        .and_then(|n| n.checked_add(tail_bytes))
        .ok_or(SegmentError::TooLarge)
}

/// Target logical bytes per compressed block. Small structural records are
/// buffered until this threshold and then flushed as one zstd frame.
pub(crate) const BLOCK_TARGET_BYTES: usize = 65_536;

/// A pending block record: the validated logical bytes and metadata needed to
/// emit a `SegmentIndexEntry` after the block is compressed.
struct PendingBlockRecord {
    namespace: u8,
    kind: u16,
    digest: [u8; 32],
    logical_bytes: Vec<u8>,
}

/// Streaming builder used to produce immutable V1 segments.
///
/// Small metadata records (below [`codec::RAW_THRESHOLD`]) are buffered and
/// flushed as compressed blocks (codec 4). Larger records are written
/// individually with per-record compression (codec 0 or 1). Metadata deltas
/// (codec 2 or 3) are always standalone and must name a metadata record
/// already pushed to this builder.
pub(crate) struct SegmentBuilder {
    file: SegmentTemporary,
    entries: Vec<SegmentIndexEntry>,
    payload_bytes: u64,
    io_buffer: Vec<u8>,
    /// Small records waiting to be compressed into a block.
    pending_block: Vec<PendingBlockRecord>,
    /// Sum of `logical_bytes.len()` across `pending_block`.
    pending_block_bytes: usize,
    /// Delta depth of every metadata record pushed so far (zero when whole).
    metadata_depths: HashMap<[u8; 32], u8>,
}

impl SegmentBuilder {
    pub(crate) fn new(directory: impl AsRef<Path>) -> Result<Self, SegmentError> {
        Self::from_temporary(SegmentTemporary::Scratch(NamedTempFile::new_in(directory)?))
    }

    pub(super) fn in_catalog(directory: Arc<PrivateDirectory>) -> Result<Self, SegmentError> {
        let (name, file) = super::catalog::reserve_catalog_temporary(&directory)?;
        Self::from_temporary(SegmentTemporary::Held(HeldTemporary {
            directory,
            name,
            file,
        }))
    }

    fn from_temporary(mut file: SegmentTemporary) -> Result<Self, SegmentError> {
        let prefix = encode_segment_prefix()?;
        debug_assert_eq!(prefix.len(), SEGMENT_PREFIX_ENCODED_SIZE);
        file.as_file_mut().write_all(&prefix)?;
        Ok(Self {
            file,
            entries: Vec::new(),
            payload_bytes: 0,
            io_buffer: vec![0; HASH_BUFFER_SIZE],
            pending_block: Vec::new(),
            pending_block_bytes: 0,
            metadata_depths: HashMap::new(),
        })
    }

    /// Payload bytes written so far plus pending block bytes counted at their
    /// uncompressed size, an upper bound on the sealed payload.
    pub(crate) fn projected_payload_bytes(&self) -> u64 {
        self.payload_bytes
            .saturating_add(self.pending_block_bytes as u64)
    }

    /// Delta depth of a metadata record already in this builder, if any.
    pub(crate) fn metadata_depth(&self, digest: [u8; 32]) -> Option<u8> {
        self.metadata_depths.get(&digest).copied()
    }

    /// Appends a delta record. Its base must already be in this builder with
    /// room for one more link under [`SEGMENT_MAX_DELTA_DEPTH`]. Returns the
    /// record's depth.
    pub(crate) fn push_delta(
        &mut self,
        prepared: PreparedSegmentDelta<'_>,
    ) -> Result<u8, SegmentError> {
        let record = prepared.logical;
        let base_depth = self
            .metadata_depth(prepared.base)
            .ok_or(SegmentError::Format("delta base is not in the segment"))?;
        if base_depth >= SEGMENT_MAX_DELTA_DEPTH {
            return Err(SegmentError::Format("delta chain exceeds depth limit"));
        }
        let depth = base_depth + 1;
        self.write_standalone(record, prepared.physical, Some(prepared.base), depth)?;
        self.metadata_depths.insert(record.digest, depth);
        Ok(depth)
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, record: SegmentRecord<'_>) -> Result<(), SegmentError> {
        self.push_prepared(prepare_record(CheckedRecord::check(record)?)?)
    }

    pub(crate) fn push_prepared(
        &mut self,
        prepared: PreparedSegmentRecord<'_>,
    ) -> Result<(), SegmentError> {
        let record = prepared.logical;
        if record.namespace == METADATA_NAMESPACE {
            self.metadata_depths.insert(record.digest, 0);
        }

        // Route small metadata records into the pending block buffer.
        // Content namespace records are never block-compressed (they have their
        // own delta/envelope compression).
        if record.namespace == METADATA_NAMESPACE && record.bytes.len() < codec::RAW_THRESHOLD {
            self.pending_block.push(PendingBlockRecord {
                namespace: record.namespace,
                kind: record.kind,
                digest: record.digest,
                logical_bytes: record.bytes.to_vec(),
            });
            self.pending_block_bytes += record.bytes.len();
            if self.pending_block_bytes >= BLOCK_TARGET_BYTES {
                self.flush_pending_block()?;
            }
            return Ok(());
        }

        // Large record: write individually with per-record compression.
        self.write_standalone(record, prepared.physical, None, 0)
    }

    fn write_standalone(
        &mut self,
        record: SegmentRecord<'_>,
        physical: PhysicalPayload,
        delta_base: Option<[u8; 32]>,
        delta_depth: u8,
    ) -> Result<(), SegmentError> {
        if self.entries.len() == MAX_SEGMENT_ENTRIES {
            return Err(SegmentError::TooManyEntries);
        }
        let stored_length = physical.bytes.len() as u64;
        if self
            .payload_bytes
            .checked_add(stored_length)
            .filter(|n| *n <= MAX_SEGMENT_PAYLOAD_BYTES)
            .is_none()
        {
            return Err(SegmentError::TooLarge);
        }
        let offset = PREFIX_LEN + self.payload_bytes;
        self.file.as_file_mut().write_all(&physical.bytes)?;
        self.payload_bytes += stored_length;
        self.entries.push(SegmentIndexEntry {
            namespace: record.namespace,
            kind: record.kind,
            digest: record.digest,
            offset,
            codec: physical.codec.to_byte(),
            stored_length,
            logical_length: physical.logical_length,
            delta_base,
            delta_depth,
        });
        Ok(())
    }

    /// Compresses the pending block records into one zstd frame and writes it.
    fn flush_pending_block(&mut self) -> Result<(), SegmentError> {
        if self.pending_block.is_empty() {
            return Ok(());
        }

        // Sort records by (namespace, digest) — the same deterministic order
        // the reader uses to reconstruct within-block positions.
        self.pending_block
            .sort_unstable_by_key(|r| (r.namespace, r.digest));

        // Concatenate logical bytes.
        let total_logical: usize = self.pending_block_bytes;
        let mut concatenated = Vec::with_capacity(total_logical);
        for record in &self.pending_block {
            concatenated.extend_from_slice(&record.logical_bytes);
        }

        // Compress as one zstd frame.
        let compressed = zstd::bulk::compress(&concatenated, codec::ZSTD_LEVEL)
            .map_err(codec::CodecError::Zstd)?;

        // Check limits.
        let entry_count = self.pending_block.len();
        if self.entries.len() + entry_count > MAX_SEGMENT_ENTRIES {
            return Err(SegmentError::TooManyEntries);
        }
        let stored_length = compressed.len() as u64;
        if self
            .payload_bytes
            .checked_add(stored_length)
            .filter(|n| *n <= MAX_SEGMENT_PAYLOAD_BYTES)
            .is_none()
        {
            return Err(SegmentError::TooLarge);
        }

        // Write compressed block.
        let block_offset = PREFIX_LEN + self.payload_bytes;
        self.file.as_file_mut().write_all(&compressed)?;
        self.payload_bytes += stored_length;

        // Emit one SegmentIndexEntry per record. All share the same
        // (offset, stored_length); each has its own logical_length.
        for record in self.pending_block.drain(..) {
            self.entries.push(SegmentIndexEntry {
                namespace: record.namespace,
                kind: record.kind,
                digest: record.digest,
                offset: block_offset,
                codec: Codec::ZstdBlock.to_byte(),
                stored_length,
                logical_length: record.logical_bytes.len() as u64,
                delta_base: None,
                delta_depth: 0,
            });
        }
        self.pending_block_bytes = 0;
        Ok(())
    }

    pub(crate) fn seal(mut self) -> Result<SealedSegment, SegmentError> {
        // Flush any remaining pending block records.
        self.flush_pending_block()?;

        let index_start = PREFIX_LEN
            .checked_add(self.payload_bytes)
            .ok_or(SegmentError::TooLarge)?;
        let footer = emit_cumulative_tail(
            self.file.as_file_mut(),
            &mut self.entries,
            index_start,
            &mut self.io_buffer,
        )?;
        crate::publication_fault::before("packed.segment.seal-flush")?;
        self.file.as_file_mut().flush()?;

        Ok(SealedSegment {
            file: self.file,
            id: footer.segment_id(),
            metadata: metadata(&footer),
        })
    }
}

/// Replaces the V1 cumulative index/directory/footer at `index_start`.
///
/// Payload bytes before `index_start` are never rewritten. `entries` is sorted
/// in place and the supplied I/O buffer is reused while hashing the complete
/// body. On success the file length is exactly the returned footer length.
pub(crate) fn emit_cumulative_tail(
    file: &mut File,
    entries: &mut [SegmentIndexEntry],
    index_start: u64,
    io_buffer: &mut Vec<u8>,
) -> Result<SegmentFooter, SegmentError> {
    if entries.len() > MAX_SEGMENT_ENTRIES {
        return Err(SegmentError::TooManyEntries);
    }
    let payload_bytes = index_start
        .checked_sub(PREFIX_LEN)
        .ok_or(SegmentError::Format("index start"))?;
    if payload_bytes > MAX_SEGMENT_PAYLOAD_BYTES {
        return Err(SegmentError::TooLarge);
    }
    entries.sort_unstable_by_key(key);
    if entries.windows(2).any(|w| key(&w[0]) == key(&w[1])) {
        return Err(SegmentError::DuplicateKey);
    }

    file.set_len(index_start)?;
    file.seek(SeekFrom::Start(index_start))?;
    let page_count = entries.len().div_ceil(MAX_INDEX_PAGE_ENTRIES);
    let mut pages = Vec::with_capacity(page_count);
    let mut page = SegmentIndexPage {
        entries: Vec::with_capacity(MAX_INDEX_PAGE_ENTRIES),
    };
    for chunk in entries.chunks(MAX_INDEX_PAGE_ENTRIES) {
        page.entries.clear();
        page.entries.extend_from_slice(chunk);
        let offset = file.stream_position()?;
        let encoded = encode_segment_index_page(&page)?;
        let length = u64::try_from(encoded.len()).map_err(|_| SegmentError::TooLarge)?;
        file.write_all(&encoded)?;
        pages.push(SegmentDirectoryEntry {
            first_key: SegmentIndexKey {
                namespace: chunk[0].namespace,
                digest: chunk[0].digest,
            },
            offset,
            length,
            page_digest: *blake3::hash(&encoded).as_bytes(),
        });
    }

    let directory_offset = file.stream_position()?;
    let encoded = encode_segment_directory(&SegmentDirectory { pages })?;
    let directory_length = u64::try_from(encoded.len()).map_err(|_| SegmentError::TooLarge)?;
    file.write_all(&encoded)?;
    let body_length = directory_offset
        .checked_add(directory_length)
        .ok_or(SegmentError::TooLarge)?;
    let tail_length = body_length
        .checked_sub(index_start)
        .and_then(|length| length.checked_add(FOOTER_LEN))
        .ok_or(SegmentError::TooLarge)?;
    if tail_length > MAX_SEGMENT_TAIL_BYTES {
        return Err(SegmentError::TooLarge);
    }

    if io_buffer.len() != HASH_BUFFER_SIZE {
        io_buffer.resize(HASH_BUFFER_SIZE, 0);
    }
    let body_digest = hash_range_buffered(file, 0, body_length, io_buffer)?;
    let total_length = body_length
        .checked_add(FOOTER_LEN)
        .ok_or(SegmentError::TooLarge)?;
    let footer = SegmentFooter {
        total_length,
        object_count: entries.len() as u64,
        index_start,
        directory_offset,
        directory_length,
        body_digest,
    };
    let encoded = encode_segment_footer(&footer)?;
    debug_assert_eq!(encoded.len(), SEGMENT_FOOTER_ENCODED_SIZE);
    file.seek(SeekFrom::Start(body_length))?;
    file.write_all(&encoded)?;
    file.set_len(total_length)?;
    Ok(footer)
}

pub(crate) struct SegmentReader {
    /// Shared with every selection taken from this reader. Reads after `open`
    /// are positioned, so they never contend on the handle's cursor.
    file: Arc<File>,
    id: SegmentId,
    metadata: SegmentMetadata,
    entries_by_key: Vec<SegmentIndexEntry>,
    /// For codec=4 entries: byte offset of this record within the decompressed
    /// block. Zero for non-block entries. Indexed in parallel with
    /// `entries_by_key`.
    block_logical_offsets: Vec<u64>,
    /// Authenticated aggregate logical size for each entry's block. Zero for
    /// non-block entries. Indexed in parallel with `entries_by_key`.
    block_logical_lengths: Vec<usize>,
    /// Decompressed blocks keyed by physical offset, with FIFO insertion order
    /// so eviction never scans the map on the lookup path.
    block_cache: Arc<BlockCache>,
}

impl SegmentReader {
    /// Opens and fully authenticates the body once. Payloads are not retained.
    pub(crate) fn open(mut file: File) -> Result<Self, SegmentError> {
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        super::trace::test_content_reads::observe(
            super::trace::test_content_reads::ReadWork::SealedAuthentication,
        );
        let actual_len = file.metadata()?.len();
        // Bound all subsequent allocations, including a forged directory length.
        const MAX_PHYSICAL_BYTES: u64 =
            MAX_SEGMENT_PAYLOAD_BYTES + MAX_SEGMENT_TAIL_BYTES + FOOTER_LEN;
        if !(PREFIX_LEN + FOOTER_LEN..=MAX_PHYSICAL_BYTES).contains(&actual_len) {
            return Err(SegmentError::Format("truncated or oversized"));
        }
        decode_segment_prefix(&read_range(&mut file, 0, PREFIX_LEN)?)?;

        let footer_offset = actual_len - FOOTER_LEN;
        let footer = decode_segment_footer(&read_range(&mut file, footer_offset, FOOTER_LEN)?)?;
        if footer.total_length != actual_len
            || footer.object_count > MAX_SEGMENT_ENTRIES as u64
            || footer.index_start < PREFIX_LEN
            || footer.index_start - PREFIX_LEN > MAX_SEGMENT_PAYLOAD_BYTES
            || footer.directory_offset < footer.index_start
            || footer
                .index_start
                .checked_add(MAX_SEGMENT_TAIL_BYTES)
                .is_none_or(|tail_end| actual_len > tail_end)
            || footer.directory_offset.checked_add(footer.directory_length) != Some(footer_offset)
        {
            return Err(SegmentError::Format("footer offsets"));
        }
        if hash_range(&mut file, 0, footer_offset)? != footer.body_digest {
            return Err(SegmentError::BodyDigest);
        }

        let raw_directory =
            read_range(&mut file, footer.directory_offset, footer.directory_length)?;
        let directory = decode_segment_directory(&raw_directory)?.pages;
        if directory
            .windows(2)
            .any(|w| directory_key(&w[0]) >= directory_key(&w[1]))
        {
            return Err(SegmentError::Format("directory ordering"));
        }

        let mut all_entries = Vec::new();
        let mut next_page_offset = footer.index_start;
        let mut previous = None;
        for descriptor in &directory {
            if descriptor.offset != next_page_offset
                || descriptor
                    .offset
                    .checked_add(descriptor.length)
                    .is_none_or(|end| end > footer.directory_offset)
            {
                return Err(SegmentError::Format("page bounds"));
            }
            next_page_offset = descriptor.offset + descriptor.length;
            let page = read_range(&mut file, descriptor.offset, descriptor.length)?;
            if blake3::hash(&page).as_bytes() != &descriptor.page_digest {
                return Err(SegmentError::PageDigest);
            }
            let entries = decode_segment_index_page(&page)?.entries;
            if entries.is_empty()
                || entries.len() > MAX_INDEX_PAGE_ENTRIES
                || entries.first().map(key) != Some(directory_key(descriptor))
            {
                return Err(SegmentError::Format("directory first key"));
            }
            for entry in &entries {
                if previous.is_some_and(|old| old >= key(entry)) {
                    return Err(SegmentError::Format("index ordering"));
                }
                previous = Some(key(entry));
            }
            if all_entries.len() + entries.len() > MAX_SEGMENT_ENTRIES {
                return Err(SegmentError::TooManyEntries);
            }
            all_entries.extend(entries);
        }
        if next_page_offset != footer.directory_offset
            || all_entries.len() as u64 != footer.object_count
            || (footer.object_count == 0) != directory.is_empty()
        {
            return Err(SegmentError::Format("object count or index coverage"));
        }

        // Payload ranges must cover precisely the payload body. For codec=4
        // (ZstdBlock) entries, multiple entries share the same (offset,
        // stored_length) — they belong to the same compressed block.
        // Deduplicate by (offset, stored_length) to get the unique payload
        // regions, then check contiguous coverage.
        all_entries.sort_unstable_by_key(|entry| (entry.offset, entry.stored_length));
        {
            let mut next_payload_offset = PREFIX_LEN;
            let mut prev_region: Option<((u64, u64), u8)> = None;
            for entry in &all_entries {
                if entry.logical_length > codec::HARD_LOGICAL_RECORD_BYTES as u64 {
                    return Err(SegmentError::Format("payload offsets or logical length"));
                }
                let region = (entry.offset, entry.stored_length);
                if let Some((previous_region, previous_codec)) = prev_region
                    && previous_region == region
                {
                    if previous_codec != Codec::ZstdBlock.to_byte()
                        || entry.codec != Codec::ZstdBlock.to_byte()
                    {
                        return Err(SegmentError::Format(
                            "overlapping payload regions are not one block",
                        ));
                    }
                    continue;
                }
                if entry.offset != next_payload_offset
                    || entry
                        .offset
                        .checked_add(entry.stored_length)
                        .is_none_or(|end| end > footer.index_start)
                {
                    return Err(SegmentError::Format("payload offsets or logical length"));
                }
                next_payload_offset = entry.offset + entry.stored_length;
                prev_region = Some((region, entry.codec));
            }
            if next_payload_offset != footer.index_start {
                return Err(SegmentError::Format("payload coverage"));
            }
        }

        // Re-sort by key for binary-search lookup.
        all_entries.sort_unstable_by_key(key);
        validate_delta_chains(&all_entries)?;

        // Derive each block's exact logical extent from its authenticated index
        // membership before any compressed payload can be decoded.
        let (block_logical_offsets, block_logical_lengths) =
            compute_block_logical_offsets(&all_entries)?;

        Ok(Self {
            file: Arc::new(file),
            id: footer.segment_id(),
            metadata: metadata(&footer),
            entries_by_key: all_entries,
            block_logical_offsets,
            block_logical_lengths,
            block_cache: Arc::new(BlockCache::new(BLOCK_CACHE_BUDGET_BYTES)),
        })
    }

    /// The authenticated file alone. A selection still in flight keeps the
    /// shared handle, so this then takes a second descriptor for the same file.
    pub(super) fn into_file(self) -> io::Result<File> {
        Arc::try_unwrap(self.file).or_else(|shared| shared.try_clone())
    }

    pub(crate) fn id(&self) -> SegmentId {
        self.id
    }

    pub(crate) fn metadata(&self) -> SegmentMetadata {
        self.metadata
    }

    /// Borrows the index decoded and authenticated by `open`.
    pub(crate) fn authenticated_entries(&self) -> &[SegmentIndexEntry] {
        &self.entries_by_key
    }

    /// Drop decompressed block scratch between streaming repack reads rather
    /// than retaining the reader's normal bounded working set.
    pub(crate) fn clear_block_cache(&mut self) {
        self.block_cache.clear();
    }

    /// Returns the authenticated index entry for a key without reading its payload.
    pub(crate) fn entry(&self, namespace: u8, digest: [u8; 32]) -> Option<&SegmentIndexEntry> {
        self.entries_by_key
            .binary_search_by_key(&(namespace, digest), key)
            .ok()
            .map(|index| &self.entries_by_key[index])
    }

    pub(super) fn select_content(
        &mut self,
        digest: [u8; 32],
    ) -> Result<
        Option<(
            SegmentIndexEntry,
            super::content_read::SelectedSegmentContent,
        )>,
        SegmentError,
    > {
        let Some(index) = self
            .entries_by_key
            .binary_search_by_key(&(CONTENT_NAMESPACE, digest), key)
            .ok()
        else {
            return Ok(None);
        };
        let entry = &self.entries_by_key[index];
        let selected = super::content_read::SelectedSegmentContent::shared(entry, &self.file)?;
        Ok(Some((entry.clone(), selected)))
    }

    /// Binds a record to the bounded physical sources that rebuild it, without
    /// reading any of them: at most `SEGMENT_MAX_DELTA_DEPTH + 1` index
    /// searches, and one cache probe for a block-compressed whole record.
    pub(super) fn select_record(
        &self,
        namespace: u8,
        digest: [u8; 32],
    ) -> Result<Option<(&SegmentIndexEntry, SelectedSegmentRecord)>, SegmentError> {
        let Ok(index) = self
            .entries_by_key
            .binary_search_by_key(&(namespace, digest), key)
        else {
            return Ok(None);
        };
        Ok(Some((
            &self.entries_by_key[index],
            self.select_index(index)?,
        )))
    }

    /// `open` proved every link's base is in this segment with a depth exactly
    /// one lower, so the walk ends within [`SEGMENT_MAX_DELTA_DEPTH`] links.
    fn select_index(&self, index: usize) -> Result<SelectedSegmentRecord, SegmentError> {
        let mut links = Vec::new();
        let mut cursor = index;
        while let Some(base) = self.entries_by_key[cursor].delta_base {
            if links.len() == SEGMENT_MAX_DELTA_DEPTH as usize {
                return Err(SegmentError::Format("delta chain exceeds depth limit"));
            }
            let entry = &self.entries_by_key[cursor];
            links.push(SelectedLink {
                codec: entry.codec,
                logical_length: entry.logical_length,
                range: ContentRange::shared(&self.file, entry.offset, entry.stored_length)?,
            });
            cursor = self
                .entries_by_key
                .binary_search_by_key(&(METADATA_NAMESPACE, base), key)
                .map_err(|_| SegmentError::Format("delta base is not in the segment"))?;
        }
        // Patches apply from the whole record upward.
        links.reverse();
        Ok(SelectedSegmentRecord::new(
            self.entries_by_key[index].clone(),
            self.select_whole(cursor)?,
            links,
        ))
    }

    fn select_whole(&self, index: usize) -> Result<SelectedWhole, SegmentError> {
        let entry = &self.entries_by_key[index];
        let codec = Codec::from_byte(entry.codec)?;
        if codec.is_delta() {
            return Err(SegmentError::Format("delta entry read as a whole record"));
        }
        if codec != Codec::ZstdBlock {
            return Ok(SelectedWhole::Record {
                codec: entry.codec,
                logical_length: entry.logical_length,
                range: ContentRange::shared(&self.file, entry.offset, entry.stored_length)?,
            });
        }
        let read_limit = |_| SegmentError::ReadLimit {
            minimum: usize::MAX,
        };
        // The block's exact aggregate logical size and this record's place in
        // it both come from the authenticated index. A warm block is shared; a
        // cold one is decompressed, and cached, by whoever reads the selection.
        let source = match self.block_cache.get(entry.offset) {
            Some(block) => BlockSource::Warm(block),
            None => BlockSource::Cold(ContentRange::shared(
                &self.file,
                entry.offset,
                entry.stored_length,
            )?),
        };
        Ok(SelectedWhole::Block(SelectedBlockRecord {
            cache: Arc::clone(&self.block_cache),
            block_offset: entry.offset,
            block_logical_length: self.block_logical_lengths[index],
            within_block_offset: usize::try_from(self.block_logical_offsets[index])
                .map_err(read_limit)?,
            logical_length: usize::try_from(entry.logical_length).map_err(read_limit)?,
            source,
        }))
    }

    /// Returns the authenticated index entry and its logically verified payload.
    /// The index is neither read nor decoded again, and the payload length is
    /// checked against `max` before allocating its output buffer.
    pub(crate) fn lookup_entry_bounded(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
        max: usize,
    ) -> Result<Option<(&SegmentIndexEntry, VerifiedPayload)>, SegmentError> {
        let wanted = (namespace, digest);
        let Ok(index) = self.entries_by_key.binary_search_by_key(&wanted, key) else {
            return Ok(None);
        };
        let logical_length =
            usize::try_from(self.entries_by_key[index].logical_length).map_err(|_| {
                SegmentError::ReadLimit {
                    minimum: usize::MAX,
                }
            })?;
        if logical_length > max {
            return Err(SegmentError::ReadLimit {
                minimum: logical_length,
            });
        }
        let payload = self.select_index(index)?.read()?;
        Ok(Some((&self.entries_by_key[index], payload)))
    }

    #[cfg(test)]
    pub(crate) fn lookup(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
    ) -> Result<Option<(u16, Vec<u8>)>, SegmentError> {
        Ok(self
            .lookup_entry_bounded(namespace, digest, usize::MAX)?
            .map(|(entry, payload)| (entry.kind, payload.into_bytes())))
    }
}

pub(super) fn metadata(footer: &SegmentFooter) -> SegmentMetadata {
    SegmentMetadata {
        object_count: footer.object_count,
        payload_bytes: footer.index_start - PREFIX_LEN,
        total_length: footer.total_length,
        index_start: footer.index_start,
        directory_offset: footer.directory_offset,
        directory_length: footer.directory_length,
    }
}

/// Computes the logical byte offset of each record within its compressed block.
///
/// `entries` must already be sorted by key (namespace, digest). Records with
/// codec=4 that share the same `offset` value belong to the same block. Their
/// logical bytes are concatenated in key-sorted order within the decompressed
/// block, so the offset of record i is the sum of `logical_length` of all
/// preceding records in the same block.
///
/// Non-block entries get offset 0 (unused).
fn compute_block_logical_offsets(
    entries: &[SegmentIndexEntry],
) -> Result<(Vec<u64>, Vec<usize>), SegmentError> {
    let mut offsets = vec![0u64; entries.len()];
    let mut lengths = vec![0usize; entries.len()];
    // Aggregate once per block without allocating a member list per block. A
    // second linear pass broadcasts each aggregate to its entry slots, so
    // lookups never rediscover membership.
    let mut blocks: HashMap<(u64, u64), u64> = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        if entry.codec != Codec::ZstdBlock.to_byte() {
            continue;
        }
        let logical_length = blocks
            .entry((entry.offset, entry.stored_length))
            .or_default();
        offsets[i] = *logical_length;
        *logical_length = logical_length
            .checked_add(entry.logical_length)
            .ok_or(SegmentError::Format("block logical length overflows"))?;
    }
    for logical_length in blocks.values() {
        if *logical_length > codec::MAX_BLOCK_LOGICAL_BYTES as u64 {
            return Err(SegmentError::Format("block logical length exceeds limit"));
        }
    }
    for (index, entry) in entries.iter().enumerate() {
        if entry.codec == Codec::ZstdBlock.to_byte() {
            lengths[index] = usize::try_from(blocks[&(entry.offset, entry.stored_length)])
                .map_err(|_| SegmentError::Format("block logical length exceeds limit"))?;
        }
    }
    Ok((offsets, lengths))
}

/// Proves every delta entry's chain is closed inside this segment: its base is a
/// metadata entry here and its depth is exactly the base's depth plus one.
/// Depths strictly decrease toward the base, so chains cannot cycle, and the
/// record layer already capped depth at [`SEGMENT_MAX_DELTA_DEPTH`].
///
/// `entries` must be sorted by key.
fn validate_delta_chains(entries: &[SegmentIndexEntry]) -> Result<(), SegmentError> {
    for entry in entries {
        let Some(base) = entry.delta_base else {
            continue;
        };
        let base = entries
            .binary_search_by_key(&(METADATA_NAMESPACE, base), key)
            .map(|index| &entries[index])
            .map_err(|_| SegmentError::Format("delta base is not in the segment"))?;
        if base.delta_depth.checked_add(1) != Some(entry.delta_depth) {
            return Err(SegmentError::Format("delta depth does not follow its base"));
        }
        if Codec::from_byte(entry.codec)? == Codec::Delta
            && entry.stored_length > entry.logical_length
        {
            return Err(SegmentError::Format(
                "delta patch exceeds its target length",
            ));
        }
    }
    Ok(())
}

/// A record's logical bytes, checked against its index entry as they were read: content
/// against its digest, metadata as a canonical object of the entry's kind and digest.
/// Only [`verify_logical`] makes one, so whoever holds it need not check the bytes again.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum VerifiedPayload {
    Content(VerifiedContent),
    Metadata {
        kind: u16,
        digest: [u8; 32],
        bytes: Vec<u8>,
    },
}

impl VerifiedPayload {
    pub(crate) fn kind(&self) -> u16 {
        match self {
            Self::Content(_) => 0,
            Self::Metadata { kind, .. } => *kind,
        }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::Content(content) => content.bytes(),
            Self::Metadata { bytes, .. } => bytes,
        }
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Content(content) => content.into_inner(),
            Self::Metadata { bytes, .. } => bytes,
        }
    }

    pub(crate) fn into_content(self) -> Option<VerifiedContent> {
        match self {
            Self::Content(content) => Some(content),
            Self::Metadata { .. } => None,
        }
    }

    /// The payload as a record to write elsewhere, which needs no check: it was checked
    /// as it was read.
    pub(crate) fn record(&self) -> CheckedRecord<'_> {
        match self {
            Self::Content(content) => CheckedRecord::content(content.borrowed()),
            Self::Metadata {
                kind,
                digest,
                bytes,
            } => CheckedRecord(SegmentRecord {
                namespace: METADATA_NAMESPACE,
                kind: *kind,
                digest: *digest,
                bytes,
            }),
        }
    }
}

pub(super) fn verify_logical(
    entry: &SegmentIndexEntry,
    bytes: Vec<u8>,
) -> Result<VerifiedPayload, SegmentError> {
    verify_payload(entry.namespace, entry.kind, entry.digest, bytes)
}

/// Checks `bytes` are the record keyed by `namespace`, `kind` and `digest`.
pub(super) fn verify_payload(
    namespace: u8,
    kind: u16,
    digest: [u8; 32],
    bytes: Vec<u8>,
) -> Result<VerifiedPayload, SegmentError> {
    match namespace {
        CONTENT_NAMESPACE => VerifiedContent::check(ContentId::from_digest(digest), bytes)
            .map(VerifiedPayload::Content)
            .map_err(|_| SegmentError::ObjectDigest),
        METADATA_NAMESPACE => {
            #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
            super::trace::test_content_reads::observe(
                super::trace::test_content_reads::ReadWork::PackedMetadataVerify(bytes.len()),
            );
            if ObjectId::of_canonical_bytes(&bytes).as_bytes() != &digest {
                return Err(SegmentError::ObjectDigest);
            }
            let expected =
                SegmentIndexEntry::canonical_kind(kind).ok_or(SegmentError::WrongKind)?;
            if validate_canonical_object(&bytes)? != expected {
                return Err(SegmentError::WrongKind);
            }
            Ok(VerifiedPayload::Metadata {
                kind,
                digest,
                bytes,
            })
        }
        _ => Err(SegmentError::Format("namespace")),
    }
}

fn hash_range(file: &mut File, offset: u64, length: u64) -> Result<[u8; 32], SegmentError> {
    let mut buffer = vec![0; HASH_BUFFER_SIZE];
    hash_range_buffered(file, offset, length, &mut buffer)
}

fn hash_range_buffered(
    file: &mut File,
    offset: u64,
    length: u64,
    buffer: &mut [u8],
) -> Result<[u8; 32], SegmentError> {
    if buffer.is_empty() {
        return Err(SegmentError::Format("empty I/O buffer"));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut remaining = length;
    let mut hasher = blake3::Hasher::new();
    while remaining != 0 {
        let amount = usize::try_from(remaining.min(buffer.len() as u64)).unwrap();
        file.read_exact(&mut buffer[..amount])?;
        hasher.update(&buffer[..amount]);
        remaining -= amount as u64;
    }
    Ok(*hasher.finalize().as_bytes())
}

/// The object count a segment's footer claims, read without authenticating the
/// segment. It is only a hint: a caller that acts on it opens the segment.
pub(crate) fn claimed_object_count(file: &mut File) -> Result<u64, SegmentError> {
    let actual_len = file.metadata()?.len();
    if actual_len < PREFIX_LEN + FOOTER_LEN {
        return Err(SegmentError::Format("truncated or oversized"));
    }
    let footer = read_range(file, actual_len - FOOTER_LEN, FOOTER_LEN)?;
    Ok(decode_segment_footer(&footer)?.object_count)
}

fn read_range(file: &mut File, offset: u64, length: u64) -> Result<Vec<u8>, SegmentError> {
    let size = usize::try_from(length).map_err(|_| SegmentError::Format("range too large"))?;
    let mut bytes = vec![0; size];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut bytes)?;
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    super::trace::test_content_reads::observe(
        super::trace::test_content_reads::ReadWork::SegmentRangeRead,
    );
    Ok(bytes)
}

/// The canonical root node of a content map holding `count` seeded blobs: a
/// large metadata record whose neighbours (one blob fewer) delta well against it.
#[cfg(test)]
pub(crate) fn test_content_map_root(count: usize) -> ([u8; 32], Vec<u8>) {
    let mut objects = Vec::new();
    let root = wheat_core::build_content_map(
        (0..count).map(|index| (ContentId::of(format!("member {index}").as_bytes()), 1)),
        |object| objects.push(object),
    );
    let root = ObjectId::from(root);
    let bytes = objects
        .into_iter()
        .find(|object| object.id == root)
        .expect("the builder emits its root")
        .bytes;
    (*root.as_bytes(), bytes)
}

/// The segment kind code of [`test_content_map_root`] records.
#[cfg(test)]
pub(crate) fn test_content_map_kind() -> u16 {
    SegmentIndexEntry::canonical_kind_code(wheat_core::CanonicalObjectKind::ContentMapNode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content_record(bytes: &[u8]) -> SegmentRecord<'_> {
        SegmentRecord {
            namespace: CONTENT_NAMESPACE,
            kind: 0,
            digest: *ContentId::of(bytes).as_bytes(),
            bytes,
        }
    }

    fn build(values: &[&[u8]]) -> SealedSegment {
        let mut builder = SegmentBuilder::new(std::env::temp_dir()).unwrap();
        for value in values {
            builder.push(content_record(value)).unwrap();
        }
        builder.seal().unwrap()
    }

    fn bytes(segment: &SealedSegment) -> Vec<u8> {
        let mut file = segment.file.reopen().unwrap();
        let mut result = Vec::new();
        file.read_to_end(&mut result).unwrap();
        result
    }

    fn file_with_bytes(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file
    }

    fn footer(bytes: &[u8]) -> SegmentFooter {
        decode_segment_footer(&bytes[bytes.len() - SEGMENT_FOOTER_ENCODED_SIZE..]).unwrap()
    }

    fn repair_body_digest(bytes: &mut [u8]) {
        let footer_at = bytes.len() - SEGMENT_FOOTER_ENCODED_SIZE;
        let mut value = decode_segment_footer(&bytes[footer_at..]).unwrap();
        value.body_digest = *blake3::hash(&bytes[..footer_at]).as_bytes();
        bytes[footer_at..].copy_from_slice(&encode_segment_footer(&value).unwrap());
    }

    #[test]
    fn canonical_records_namespaces_readback_and_exact_coverage() {
        let first = b"first payload".as_slice();
        let second = b"second payload".as_slice();
        let segment = build(&[first, second]);
        let raw = bytes(&segment);
        let decoded_footer = footer(&raw);

        decode_segment_prefix(&raw[..SEGMENT_PREFIX_ENCODED_SIZE]).unwrap();
        assert_eq!(segment.id, decoded_footer.segment_id());
        assert_eq!(segment.metadata, metadata(&decoded_footer));
        assert_eq!(
            decoded_footer.index_start,
            PREFIX_LEN + first.len() as u64 + second.len() as u64
        );
        assert_eq!(
            decoded_footer.directory_offset + decoded_footer.directory_length,
            raw.len() as u64 - FOOTER_LEN
        );
        assert_eq!(
            decoded_footer.body_digest,
            *blake3::hash(&raw[..raw.len() - SEGMENT_FOOTER_ENCODED_SIZE]).as_bytes()
        );

        let directory = decode_segment_directory(
            &raw[decoded_footer.directory_offset as usize
                ..(decoded_footer.directory_offset + decoded_footer.directory_length) as usize],
        )
        .unwrap();
        assert_eq!(directory.pages.len(), 1);
        let descriptor = &directory.pages[0];
        let page = decode_segment_index_page(
            &raw[descriptor.offset as usize..(descriptor.offset + descriptor.length) as usize],
        )
        .unwrap();
        assert!(
            page.entries
                .iter()
                .all(|entry| { entry.namespace == SEGMENT_NAMESPACE_CONTENT && entry.kind == 0 })
        );

        let mut reader = SegmentReader::open(segment.file.reopen().unwrap()).unwrap();
        assert_eq!(reader.id(), segment.id);
        assert_eq!(reader.metadata(), segment.metadata);
        assert_eq!(
            reader
                .lookup(CONTENT_NAMESPACE, *ContentId::of(second).as_bytes())
                .unwrap(),
            Some((0, second.to_vec()))
        );
        assert_eq!(reader.lookup(METADATA_NAMESPACE, [7; 32]).unwrap(), None);
    }

    #[test]
    fn zero_length_payload_before_a_nonempty_payload_authenticates() {
        let empty = b"".as_slice();
        let nonempty = b"payload".as_slice();
        let segment = build(&[empty, nonempty]);
        let mut reader = SegmentReader::open(segment.file.reopen().unwrap()).unwrap();
        assert_eq!(
            reader
                .lookup(CONTENT_NAMESPACE, *ContentId::of(empty).as_bytes())
                .unwrap(),
            Some((0, Vec::new()))
        );
        assert_eq!(
            reader
                .lookup(CONTENT_NAMESPACE, *ContentId::of(nonempty).as_bytes())
                .unwrap(),
            Some((0, nonempty.to_vec()))
        );
    }

    #[test]
    fn edit_metadata_packs_and_reads_back() {
        let edit = wheat_core::EditRecord::new(
            "edited.txt",
            wheat_core::EditOperation::ExactFile {
                expected: None,
                replacement: Some(wheat_core::FileValue {
                    content: ContentId::of(b"replacement"),
                    kind: wheat_core::FileKind::Regular,
                }),
            },
        )
        .unwrap();
        let canonical = edit.canonical_bytes();
        let digest = *ObjectId::of_canonical_bytes(&canonical).as_bytes();
        let kind = SegmentIndexEntry::canonical_kind_code(wheat_core::CanonicalObjectKind::Edit);
        assert_eq!(kind, 16);

        let directory = tempfile::tempdir().unwrap();
        let mut builder = SegmentBuilder::new(directory.path()).unwrap();
        builder
            .push(SegmentRecord {
                namespace: METADATA_NAMESPACE,
                kind,
                digest,
                bytes: &canonical,
            })
            .unwrap();
        let segment = builder.seal().unwrap();
        let mut reader = SegmentReader::open(segment.file.reopen().unwrap()).unwrap();
        assert_eq!(
            reader.lookup(METADATA_NAMESPACE, digest).unwrap(),
            Some((kind, canonical.clone()))
        );
        let wrong_known_kind =
            SegmentIndexEntry::canonical_kind_code(wheat_core::CanonicalObjectKind::Tree);
        assert!(matches!(
            verify_logical(
                &SegmentIndexEntry {
                    namespace: METADATA_NAMESPACE,
                    kind: wrong_known_kind,
                    digest,
                    offset: 0,
                    codec: 0,
                    stored_length: canonical.len() as u64,
                    logical_length: canonical.len() as u64,
                    delta_base: None,
                    delta_depth: 0,
                },
                canonical.clone(),
            ),
            Err(SegmentError::WrongKind)
        ));
    }

    #[test]
    fn rejects_invalid_namespace_kinds_and_truncation() {
        let directory = tempfile::tempdir().unwrap();
        for (namespace, kind) in [
            (0, 0),
            (CONTENT_NAMESPACE, 1),
            (METADATA_NAMESPACE, 0),
            (METADATA_NAMESPACE, 26),
        ] {
            let mut builder = SegmentBuilder::new(directory.path()).unwrap();
            assert!(matches!(
                builder.push(SegmentRecord {
                    namespace,
                    kind,
                    digest: [0; 32],
                    bytes: b"x"
                }),
                Err(SegmentError::Format("namespace/kind"))
            ));
        }

        let segment = build(&[b"payload"]);
        let mut raw = bytes(&segment);
        raw.pop();
        assert!(SegmentReader::open(file_with_bytes(&raw)).is_err());
    }

    #[test]
    fn rejects_corrupt_body_and_page_digest() {
        let segment = build(&[b"payload"]);
        let mut raw = bytes(&segment);
        raw[SEGMENT_PREFIX_ENCODED_SIZE] ^= 1;
        assert!(matches!(
            SegmentReader::open(file_with_bytes(&raw)),
            Err(SegmentError::BodyDigest)
        ));

        let mut raw = bytes(&segment);
        let value = footer(&raw);
        raw[value.index_start as usize + 4] ^= 1;
        repair_body_digest(&mut raw);
        assert!(matches!(
            SegmentReader::open(file_with_bytes(&raw)),
            Err(SegmentError::PageDigest)
        ));
    }

    fn replace_page(raw: &mut [u8], mutate: impl FnOnce(&mut SegmentIndexPage)) {
        let value = footer(raw);
        let directory_range = value.directory_offset as usize
            ..(value.directory_offset + value.directory_length) as usize;
        let mut directory = decode_segment_directory(&raw[directory_range.clone()]).unwrap();
        let descriptor = &mut directory.pages[0];
        let page_range =
            descriptor.offset as usize..(descriptor.offset + descriptor.length) as usize;
        let mut page = decode_segment_index_page(&raw[page_range.clone()]).unwrap();
        mutate(&mut page);
        let encoded = encode_segment_index_page(&page).unwrap();
        assert_eq!(encoded.len(), page_range.len());
        raw[page_range].copy_from_slice(&encoded);
        descriptor.page_digest = *blake3::hash(&encoded).as_bytes();
        let encoded_directory = encode_segment_directory(&directory).unwrap();
        assert_eq!(encoded_directory.len(), directory_range.len());
        raw[directory_range].copy_from_slice(&encoded_directory);
        repair_body_digest(raw);
    }

    #[test]
    fn rejects_page_ordering_and_non_covering_payload_offsets() {
        let segment = build(&[b"a", b"b"]);
        let mut raw = bytes(&segment);
        replace_page(&mut raw, |page| page.entries.swap(0, 1));
        assert!(matches!(
            SegmentReader::open(file_with_bytes(&raw)),
            Err(SegmentError::Format("directory first key"))
                | Err(SegmentError::Format("index ordering"))
        ));

        let mut raw = bytes(&segment);
        replace_page(&mut raw, |page| page.entries[0].offset += 1);
        assert!(matches!(
            SegmentReader::open(file_with_bytes(&raw)),
            Err(SegmentError::Format("payload offsets or logical length"))
        ));
    }

    /// Creates a small Edit metadata record (always <1024 bytes, so
    /// SegmentBuilder will route it to block compression).
    fn make_edit(path: &str) -> (u16, [u8; 32], Vec<u8>) {
        let edit = wheat_core::EditRecord::new(
            path,
            wheat_core::EditOperation::ExactFile {
                expected: None,
                replacement: Some(wheat_core::FileValue {
                    content: ContentId::of(path.as_bytes()),
                    kind: wheat_core::FileKind::Regular,
                }),
            },
        )
        .unwrap();
        let canonical = edit.canonical_bytes();
        let digest = *ObjectId::of_canonical_bytes(&canonical).as_bytes();
        let kind = SegmentIndexEntry::canonical_kind_code(wheat_core::CanonicalObjectKind::Edit);
        (kind, digest, canonical)
    }

    #[test]
    fn rejects_raw_entry_overlapping_a_shared_block_range() {
        let directory = tempfile::tempdir().unwrap();
        let mut builder = SegmentBuilder::new(directory.path()).unwrap();
        for path in ["overlap-a", "overlap-b"] {
            let (kind, digest, canonical) = make_edit(path);
            builder
                .push(SegmentRecord {
                    namespace: METADATA_NAMESPACE,
                    kind,
                    digest,
                    bytes: &canonical,
                })
                .unwrap();
        }
        let segment = builder.seal().unwrap();
        let mut raw = bytes(&segment);
        replace_page(&mut raw, |page| {
            assert_eq!(page.entries[0].offset, page.entries[1].offset);
            page.entries[1].codec = Codec::Raw.to_byte();
            page.entries[1].logical_length = page.entries[1].stored_length;
        });
        assert!(matches!(
            SegmentReader::open(file_with_bytes(&raw)),
            Err(SegmentError::Format(
                "overlapping payload regions are not one block"
            ))
        ));
    }

    #[test]
    fn block_layout_rejects_forged_aggregate_limits_and_overflow() {
        let block_entry = |logical_length| SegmentIndexEntry {
            namespace: METADATA_NAMESPACE,
            kind: 16,
            digest: [logical_length as u8; 32],
            offset: PREFIX_LEN,
            codec: Codec::ZstdBlock.to_byte(),
            stored_length: 32,
            logical_length,
            delta_base: None,
            delta_depth: 0,
        };

        assert!(matches!(
            compute_block_logical_offsets(&[
                block_entry(codec::MAX_BLOCK_LOGICAL_BYTES as u64),
                block_entry(1),
            ]),
            Err(SegmentError::Format("block logical length exceeds limit"))
        ));
        assert!(matches!(
            compute_block_logical_offsets(&[block_entry(u64::MAX), block_entry(1)]),
            Err(SegmentError::Format("block logical length overflows"))
        ));
    }

    #[test]
    fn block_cache_stays_within_its_byte_budget_without_map_scans() {
        let cache = BlockCache::new(BLOCK_CACHE_BUDGET_BYTES);
        let block_size = codec::MAX_BLOCK_LOGICAL_BYTES / 4;
        for offset in 0..32_u64 {
            cache.insert(offset, vec![0; block_size]);
            let (_, _, accounted, resident) = cache.test_usage();
            assert!(accounted <= BLOCK_CACHE_BUDGET_BYTES);
            assert_eq!(accounted, resident);
        }
        let (blocks, queued, _, _) = cache.test_usage();
        assert!(blocks < 32);
        assert_eq!(blocks, queued);
        // A block cached twice stays one entry, so eviction accounting holds.
        let first = cache.insert(31, vec![1; block_size]);
        assert_eq!(first[0], 0);
        assert_eq!(cache.test_usage().0, blocks);
    }

    #[test]
    fn block_compressed_metadata_records_read_back_correctly() {
        // Push enough small metadata records to trigger block compression.
        let directory = tempfile::tempdir().unwrap();
        let mut builder = SegmentBuilder::new(directory.path()).unwrap();
        let mut expected: Vec<(u16, [u8; 32], Vec<u8>)> = Vec::new();
        for i in 0..20 {
            let (kind, digest, canonical) = make_edit(&format!("file_{i:03}.txt"));
            builder
                .push(SegmentRecord {
                    namespace: METADATA_NAMESPACE,
                    kind,
                    digest,
                    bytes: &canonical,
                })
                .unwrap();
            expected.push((kind, digest, canonical));
        }
        let segment = builder.seal().unwrap();
        let mut reader = SegmentReader::open(segment.file.reopen().unwrap()).unwrap();

        // Verify every record reads back correctly.
        for (kind, digest, canonical) in &expected {
            let (got_kind, got_bytes) =
                reader.lookup(METADATA_NAMESPACE, *digest).unwrap().unwrap();
            assert_eq!(got_kind, *kind);
            assert_eq!(got_bytes, *canonical);
        }

        // Verify that block compression was actually used: at least one entry
        // has codec=4.
        let has_block = reader
            .authenticated_entries()
            .iter()
            .any(|e| e.codec == Codec::ZstdBlock.to_byte());
        assert!(
            has_block,
            "expected at least one block-compressed entry, but all entries \
             have codec {:?}",
            reader
                .authenticated_entries()
                .iter()
                .map(|e| e.codec)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn mixed_block_and_standalone_records_in_same_segment() {
        // Mix small metadata records (block-compressed) with content records
        // (always standalone).
        let directory = tempfile::tempdir().unwrap();
        let mut builder = SegmentBuilder::new(directory.path()).unwrap();

        // 10 small metadata records.
        let mut edits = Vec::new();
        for i in 0..10 {
            let (kind, digest, canonical) = make_edit(&format!("mixed_{i}.rs"));
            builder
                .push(SegmentRecord {
                    namespace: METADATA_NAMESPACE,
                    kind,
                    digest,
                    bytes: &canonical,
                })
                .unwrap();
            edits.push((digest, canonical));
        }

        // 3 content records (standalone, not block-compressed).
        let contents: Vec<Vec<u8>> = (0..3)
            .map(|i| format!("content-{i}").into_bytes())
            .collect();
        for content in &contents {
            builder.push(content_record(content)).unwrap();
        }

        let segment = builder.seal().unwrap();
        let mut reader = SegmentReader::open(segment.file.reopen().unwrap()).unwrap();

        // Verify metadata records.
        for (digest, canonical) in &edits {
            let (_, got_bytes) = reader.lookup(METADATA_NAMESPACE, *digest).unwrap().unwrap();
            assert_eq!(got_bytes, *canonical);
        }

        // Verify content records.
        for content in &contents {
            let (kind, got_bytes) = reader
                .lookup(CONTENT_NAMESPACE, *ContentId::of(content).as_bytes())
                .unwrap()
                .unwrap();
            assert_eq!(kind, 0);
            assert_eq!(got_bytes, *content);
        }

        // Verify mix of codecs: metadata should be block-compressed, content raw.
        let entries = reader.authenticated_entries();
        let metadata_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.namespace == METADATA_NAMESPACE)
            .collect();
        let content_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.namespace == CONTENT_NAMESPACE)
            .collect();
        assert!(
            metadata_entries
                .iter()
                .all(|e| e.codec == Codec::ZstdBlock.to_byte())
        );
        assert!(
            content_entries
                .iter()
                .all(|e| e.codec == Codec::Raw.to_byte())
        );
    }

    #[test]
    fn block_compression_reduces_payload_bytes() {
        // Build the same records with and without block compression by
        // controlling the record size relative to RAW_THRESHOLD.
        let directory = tempfile::tempdir().unwrap();
        let mut builder = SegmentBuilder::new(directory.path()).unwrap();
        for i in 0..20 {
            let (kind, digest, canonical) = make_edit(&format!("compress_{i:03}.txt"));
            builder
                .push(SegmentRecord {
                    namespace: METADATA_NAMESPACE,
                    kind,
                    digest,
                    bytes: &canonical,
                })
                .unwrap();
        }
        let segment = builder.seal().unwrap();
        let compressed_payload = segment.metadata.payload_bytes;
        let raw_total: u64 = reader_payload_logical_total(segment.file.reopen().unwrap());

        // Block compression should reduce payload bytes relative to the sum
        // of all logical record sizes.
        assert!(
            compressed_payload < raw_total,
            "block-compressed payload ({compressed_payload}) should be less \
             than raw total ({raw_total})"
        );
    }

    fn reader_payload_logical_total(file: File) -> u64 {
        let reader = SegmentReader::open(file).unwrap();
        reader
            .authenticated_entries()
            .iter()
            .map(|e| e.logical_length)
            .sum()
    }

    fn metadata_record(digest: [u8; 32], bytes: &[u8]) -> SegmentRecord<'_> {
        SegmentRecord {
            namespace: METADATA_NAMESPACE,
            kind: test_content_map_kind(),
            digest,
            bytes,
        }
    }

    /// One canonical record: its digest and bytes.
    type Record = ([u8; 32], Vec<u8>);

    /// A whole tip of `tip_members` members followed by a reverse chain of
    /// `links` deltas, each one member smaller than its base. Returns the
    /// sealed segment and every record pushed, tip first.
    fn delta_chain(tip_members: usize, links: usize) -> (SealedSegment, Vec<Record>) {
        let records = (0..=links)
            .map(|link| test_content_map_root(tip_members - link))
            .collect::<Vec<_>>();
        // The sealed temp file must outlive this helper, like `build`'s.
        let mut builder = SegmentBuilder::new(std::env::temp_dir()).unwrap();
        let (tip, tip_bytes) = &records[0];
        builder.push(metadata_record(*tip, tip_bytes)).unwrap();
        for pair in records.windows(2) {
            let ((base, base_bytes), (target, target_bytes)) = (&pair[0], &pair[1]);
            let target = CheckedRecord::check(metadata_record(*target, target_bytes)).unwrap();
            let prepared = prepare_delta_record(target, *base, base_bytes)
                .unwrap()
                .expect("adjacent maps delta well");
            assert!(prepared.physical.codec.is_delta());
            builder.push_delta(prepared).unwrap();
        }
        (builder.seal().unwrap(), records)
    }

    #[test]
    fn delta_chains_read_back_exactly_up_to_the_depth_limit() {
        let links = usize::from(SEGMENT_MAX_DELTA_DEPTH);
        let (segment, records) = delta_chain(200, links);
        let mut reader = SegmentReader::open(segment.file.reopen().unwrap()).unwrap();
        for (depth, (digest, bytes)) in records.iter().enumerate() {
            let (entry, read) = reader
                .lookup_entry_bounded(METADATA_NAMESPACE, *digest, usize::MAX)
                .unwrap()
                .unwrap();
            assert_eq!(usize::from(entry.delta_depth), depth);
            assert_eq!(entry.delta_base.is_some(), depth > 0);
            assert_eq!(read.bytes(), bytes.as_slice());
        }
        let deltas = records.len() - 1;
        let entries = reader.authenticated_entries();
        assert_eq!(
            projected_total_length(entries.len(), deltas, segment.metadata.payload_bytes).unwrap(),
            segment.metadata.total_length
        );
        // Whole records would have cost far more than the chain.
        let whole: usize = records.iter().map(|(_, bytes)| bytes.len()).sum();
        assert!(segment.metadata.payload_bytes * 4 < whole as u64);
    }

    #[test]
    fn builder_rejects_foreign_bases_and_chains_past_the_depth_limit() {
        let directory = tempfile::tempdir().unwrap();
        let (base, base_bytes) = test_content_map_root(50);
        let (target, target_bytes) = test_content_map_root(49);
        let mut builder = SegmentBuilder::new(directory.path()).unwrap();
        let target = CheckedRecord::check(metadata_record(target, &target_bytes)).unwrap();
        let prepared = prepare_delta_record(target, base, &base_bytes)
            .unwrap()
            .unwrap();
        assert!(matches!(
            builder.push_delta(prepared.clone()),
            Err(SegmentError::Format("delta base is not in the segment"))
        ));
        // A small base lives in a shared block; deltas against it still work.
        builder.push(metadata_record(base, &base_bytes)).unwrap();
        assert_eq!(builder.push_delta(prepared).unwrap(), 1);
        assert!(matches!(
            prepare_delta_record(
                CheckedRecord::check(content_record(b"content bytes are never deltas")).unwrap(),
                base,
                &base_bytes
            ),
            Err(SegmentError::Format(_))
        ));

        let links = usize::from(SEGMENT_MAX_DELTA_DEPTH) + 1;
        let records = (0..=links)
            .map(|link| test_content_map_root(300 - link))
            .collect::<Vec<_>>();
        let mut builder = SegmentBuilder::new(directory.path()).unwrap();
        builder
            .push(metadata_record(records[0].0, &records[0].1))
            .unwrap();
        for (index, pair) in records.windows(2).enumerate() {
            let prepared = prepare_delta_record(
                CheckedRecord::check(metadata_record(pair[1].0, &pair[1].1)).unwrap(),
                pair[0].0,
                &pair[0].1,
            )
            .unwrap()
            .unwrap();
            let result = builder.push_delta(prepared);
            if index < usize::from(SEGMENT_MAX_DELTA_DEPTH) {
                result.unwrap();
            } else {
                assert!(matches!(
                    result,
                    Err(SegmentError::Format("delta chain exceeds depth limit"))
                ));
            }
        }
    }

    #[test]
    fn open_rejects_delta_bases_outside_the_segment_and_wrong_depths() {
        let (segment, records) = delta_chain(120, 3);
        let first_delta = records[1].0;
        let raw = bytes(&segment);
        SegmentReader::open(file_with_bytes(&raw)).unwrap();

        let mut missing_base = raw.clone();
        replace_page(&mut missing_base, |page| {
            let entry = page
                .entries
                .iter_mut()
                .find(|entry| entry.digest == first_delta)
                .unwrap();
            entry.delta_base = Some([0xee; 32]);
        });
        assert!(matches!(
            SegmentReader::open(file_with_bytes(&missing_base)),
            Err(SegmentError::Format("delta base is not in the segment"))
        ));

        let mut wrong_depth = raw.clone();
        replace_page(&mut wrong_depth, |page| {
            let entry = page
                .entries
                .iter_mut()
                .find(|entry| entry.digest == first_delta)
                .unwrap();
            entry.delta_depth = 2;
        });
        assert!(matches!(
            SegmentReader::open(file_with_bytes(&wrong_depth)),
            Err(SegmentError::Format("delta depth does not follow its base"))
        ));

        // A delta whose base is itself: rejected by the record layer.
        let value = footer(&raw);
        let directory = decode_segment_directory(
            &raw[value.directory_offset as usize
                ..(value.directory_offset + value.directory_length) as usize],
        )
        .unwrap();
        let descriptor = &directory.pages[0];
        let range = descriptor.offset as usize..(descriptor.offset + descriptor.length) as usize;
        let mut page = decode_segment_index_page(&raw[range]).unwrap();
        let entry = page
            .entries
            .iter_mut()
            .find(|entry| entry.digest == first_delta)
            .unwrap();
        entry.delta_base = Some(first_delta);
        assert!(matches!(
            encode_segment_index_page(&page),
            Err(SegmentRecordError::InvalidDelta)
        ));
    }

    #[test]
    fn corrupt_delta_patch_fails_the_read_not_the_neighbours() {
        let (segment, records) = delta_chain(150, 2);
        let mut raw = bytes(&segment);
        let reader = SegmentReader::open(file_with_bytes(&raw)).unwrap();
        let target = records[2].0;
        let entry = reader
            .authenticated_entries()
            .iter()
            .find(|entry| entry.digest == target)
            .unwrap()
            .clone();
        drop(reader);
        // Flip the patch's last byte (an insert payload byte or copy operand).
        let at = (entry.offset + entry.stored_length - 1) as usize;
        raw[at] ^= 0x55;
        repair_body_digest(&mut raw);
        let mut reader = SegmentReader::open(file_with_bytes(&raw)).unwrap();
        assert!(
            reader
                .lookup_entry_bounded(METADATA_NAMESPACE, target, usize::MAX)
                .is_err()
        );
        for (digest, bytes) in &records[..2] {
            let (_, read) = reader
                .lookup_entry_bounded(METADATA_NAMESPACE, *digest, usize::MAX)
                .unwrap()
                .unwrap();
            assert_eq!(read.bytes(), bytes.as_slice());
        }
    }
}
