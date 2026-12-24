//! Building and walking chunk manifests. A blob of up to
//! [`MAX_DIRECT_CONTENT_CHUNKS`] chunks lists them in its manifest; a longer one
//! groups them into parts, each stored as content of its own, and lists those.
//!
//! Where a part ends is content-defined, like a chunk: after a chunk whose ID's
//! first eight bytes, as a little-endian number, are a multiple of [`PART_DIVISOR`],
//! once the part holds [`MIN_CONTENT_PART_CHUNKS`], or at
//! [`MAX_CONTENT_PART_CHUNKS`]. An edit changes the chunks around it and so the parts
//! around it; the other parts stay as they were. Every rule here is part of the
//! format: changing one changes how much new versions share with old ones, though
//! never what any `ContentId` names.

use wheat_core::{
    ContentChunkManifestRecord, ContentChunkPartRecord, ContentChunkRecord, ContentId,
    ContentManifestEntries, ContentPartRecord, MAX_CONTENT_CHUNK_PART_BYTES,
    MAX_CONTENT_PART_CHUNKS, MAX_DIRECT_CONTENT_CHUNKS, MIN_CONTENT_PART_CHUNKS, VerifiedContent,
    decode_content_chunk_part, encode_content_chunk_part,
};

use crate::{ContentStore, ContentStoreError, content_store::CheckedContentEpoch};

/// Past the fewest chunks, a part ends after one chunk in this many on average, so
/// parts hold about 4,096 chunks.
const PART_DIVISOR: u64 = 3072;

/// How many chunk IDs [`ContentStore::confirm`] looks up at once.
const CONFIRM_BATCH: usize = 1024;

/// Whether a part holding `count` chunks, the last of them `last`, ends there.
fn part_ends(count: usize, last: ContentId) -> bool {
    if count >= MAX_CONTENT_PART_CHUNKS {
        return true;
    }
    let bytes = last.as_bytes();
    let head = u64::from_le_bytes(bytes[..8].try_into().expect("eight bytes"));
    count >= MIN_CONTENT_PART_CHUNKS && head % PART_DIVISOR == 0
}

/// Gathers a long blob's chunks, in order, into its manifest. It holds the chunks
/// of the part being gathered, and while the blob has no more chunks than a
/// manifest lists itself, every chunk so far; once it has more, it stores each part
/// as it ends.
#[derive(Debug, Default)]
pub(crate) struct ManifestBuilder {
    /// The parts ended so far, while the blob may still be listed directly.
    held: Vec<ContentChunkRecord>,
    open: Vec<ContentChunkRecord>,
    open_length: u64,
    /// The chunks given so far.
    count: usize,
    /// The parts stored so far, once the blob has too many chunks to list.
    parts: Vec<ContentPartRecord>,
}

impl ManifestBuilder {
    /// Adds the blob's next chunk. `store` stores a part, once the blob has more
    /// chunks than a manifest lists.
    pub(crate) fn push(
        &mut self,
        chunk: ContentChunkRecord,
        mut store: impl FnMut(VerifiedContent<&[u8]>) -> Result<(), ContentStoreError>,
    ) -> Result<(), ContentStoreError> {
        self.open.push(chunk);
        self.open_length += u64::from(chunk.length);
        self.count += 1;
        if self.count == MAX_DIRECT_CONTENT_CHUNKS + 1 {
            // Too many to list: the parts ended so far are stored now.
            let mut held = std::mem::take(&mut self.held).into_iter();
            let mut run = Vec::new();
            let mut length = 0;
            for chunk in held.by_ref() {
                run.push(chunk);
                length += u64::from(chunk.length);
                if part_ends(run.len(), chunk.id) {
                    self.parts.push(store_part(&run, length, &mut store)?);
                    run.clear();
                    length = 0;
                }
            }
            debug_assert!(run.is_empty(), "held chunks end a part");
        }
        if part_ends(self.open.len(), chunk.id) {
            if self.count <= MAX_DIRECT_CONTENT_CHUNKS {
                self.held.append(&mut self.open);
            } else {
                self.parts
                    .push(store_part(&self.open, self.open_length, &mut store)?);
                self.open.clear();
            }
            self.open_length = 0;
        }
        Ok(())
    }

    /// The manifest of the blob of `logical_length` bytes whose chunks were given,
    /// storing its last part first when it has parts.
    pub(crate) fn finish(
        mut self,
        logical_length: u64,
        mut store: impl FnMut(VerifiedContent<&[u8]>) -> Result<(), ContentStoreError>,
    ) -> Result<ContentChunkManifestRecord, ContentStoreError> {
        let entries = if self.count <= MAX_DIRECT_CONTENT_CHUNKS {
            self.held.append(&mut self.open);
            ContentManifestEntries::Chunks(self.held)
        } else {
            if !self.open.is_empty() {
                self.parts
                    .push(store_part(&self.open, self.open_length, &mut store)?);
            }
            ContentManifestEntries::Parts(self.parts)
        };
        Ok(ContentChunkManifestRecord {
            logical_length,
            entries,
        })
    }
}

fn store_part(
    chunks: &[ContentChunkRecord],
    length: u64,
    store: &mut impl FnMut(VerifiedContent<&[u8]>) -> Result<(), ContentStoreError>,
) -> Result<ContentPartRecord, ContentStoreError> {
    let bytes = encode_content_chunk_part(&ContentChunkPartRecord {
        chunks: chunks.to_vec(),
    })
    .map_err(|error| ContentStoreError::Io(std::io::Error::other(error)))?;
    let content = VerifiedContent::new(bytes.as_slice());
    store(content)?;
    Ok(ContentPartRecord {
        id: content.id(),
        length,
    })
}

/// Walks a manifest's chunks in order, reading each part as it reaches it, so it
/// holds one part's chunk list at a time.
#[derive(Debug)]
pub(crate) struct ManifestChunks {
    /// The blob, named in errors.
    id: ContentId,
    chunks: std::vec::IntoIter<ContentChunkRecord>,
    parts: std::vec::IntoIter<ContentPartRecord>,
}

impl ManifestChunks {
    pub(crate) fn new(id: ContentId, manifest: ContentChunkManifestRecord) -> Self {
        let (chunks, parts) = match manifest.entries {
            ContentManifestEntries::Chunks(chunks) => (chunks, Vec::new()),
            ContentManifestEntries::Parts(parts) => (Vec::new(), parts),
        };
        Self {
            id,
            chunks: chunks.into_iter(),
            parts: parts.into_iter(),
        }
    }

    /// The next chunk. `load` reads the part named, bounded by
    /// [`MAX_CONTENT_CHUNK_PART_BYTES`], when the walk reaches it.
    pub(crate) fn next(
        &mut self,
        load: impl FnOnce(ContentId, usize) -> Result<Vec<u8>, ContentStoreError>,
    ) -> Result<Option<ContentChunkRecord>, ContentStoreError> {
        if let Some(chunk) = self.chunks.next() {
            return Ok(Some(chunk));
        }
        let Some(part) = self.parts.next() else {
            return Ok(None);
        };
        let bytes = load(part.id, MAX_CONTENT_CHUNK_PART_BYTES)?;
        let invalid = |error: wheat_core::StoreRecordError| ContentStoreError::InvalidFormat {
            id: self.id,
            reason: format!("part {}: {error}", part.id),
        };
        let record = decode_content_chunk_part(&bytes).map_err(invalid)?;
        record
            .validate(part.length, self.parts.len() == 0)
            .map_err(invalid)?;
        self.chunks = record.chunks.into_iter();
        Ok(self.chunks.next())
    }
}

/// What [`ContentStore::whole_or_manifest`] read.
#[derive(Debug)]
pub(crate) enum StoredBlob {
    /// The blob's bytes, stored whole.
    Whole(Vec<u8>),
    /// The blob's chunk manifest: it is stored as chunks.
    Chunked(ContentChunkManifestRecord),
}

impl ContentStore {
    /// `id`'s bytes, at most `max` of them, when it is stored whole, or its chunk
    /// manifest when it is stored as chunks, from one read of its record.
    pub(crate) fn whole_or_manifest(
        &self,
        id: ContentId,
        max: usize,
    ) -> Result<StoredBlob, ContentStoreError> {
        let stored = self.stored(id)?;
        if let crate::content_store::StoredContent::Envelope(header, _) = &stored
            && header.codec == crate::codec::Codec::Chunked
        {
            let crate::content_store::StoredContent::Envelope(header, payload) = stored else {
                unreachable!("matched above");
            };
            return crate::content_stream::chunk_manifest(id, header, payload)
                .map(StoredBlob::Chunked);
        }
        let first = std::cell::Cell::new(Some(stored));
        crate::content_store::resolve_delta_chain(id, max, |current| {
            first.take().map_or_else(|| self.stored(current), Ok)
        })
        .map(|content| StoredBlob::Whole(content.into_inner()))
    }

    /// Stores the chunked blob `id` as `manifest`, once [`Self::check_manifest`]
    /// finds the chunks it names, all stored here already, hold its bytes. Does
    /// nothing when `id` is stored.
    pub(crate) fn put_checked_manifest(
        &self,
        id: ContentId,
        manifest: &ContentChunkManifestRecord,
    ) -> Result<(), ContentStoreError> {
        if !self.must_replay_loose_dependencies() && self.can_reuse_for_write(id)? {
            return Ok(());
        }
        self.check_manifest_for_write(id, manifest)?;
        let envelope = crate::codec::encode_chunked_envelope(manifest)
            .map_err(|error| crate::content_store::codec_error(id, usize::MAX, error))?;
        self.put_chunk_manifest(id, envelope)
    }

    /// The manifest of `id` when it is stored as chunks; `None` for a blob stored
    /// whole.
    pub fn chunk_manifest(
        &self,
        id: ContentId,
    ) -> Result<Option<ContentChunkManifestRecord>, ContentStoreError> {
        if !crate::content_store::is_chunked_length(self.observe().logical_length(id)?) {
            return Ok(None);
        }
        match self.stored(id)? {
            crate::content_store::StoredContent::Envelope(header, payload)
                if header.codec == crate::codec::Codec::Chunked =>
            {
                crate::content_stream::chunk_manifest(id, header, payload).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Checks that the chunks `manifest` names, all stored here, hold the bytes of
    /// `id`: reads them in order through a hasher, a chunk at a time.
    pub fn check_manifest(
        &self,
        id: ContentId,
        manifest: &ContentChunkManifestRecord,
    ) -> Result<(), ContentStoreError> {
        self.check_manifest_with(id, manifest, |id, max| self.get_bounded(id, max))
    }

    pub(crate) fn check_manifest_for_write(
        &self,
        id: ContentId,
        manifest: &ContentChunkManifestRecord,
    ) -> Result<(), ContentStoreError> {
        self.write_destination().check_manifest_checked(
            id,
            manifest,
            &CheckedContentEpoch::default(),
            true,
        )
    }

    fn check_manifest_checked(
        &self,
        id: ContentId,
        manifest: &ContentChunkManifestRecord,
        epoch: &CheckedContentEpoch,
        for_write: bool,
    ) -> Result<(), ContentStoreError> {
        let Some(root) = self.loose_dependency_root().map_err(|error| match error {
            ContentStoreError::Io(error) => crate::content_store::missing_io(id, error),
            error => error,
        })?
        else {
            return self.check_manifest_with(id, manifest, |id, max| {
                if for_write {
                    self.get_bounded_for_write(id, max, epoch)
                } else {
                    self.get_bounded_for_publication(id, max, epoch)
                }
            });
        };
        let mut evidence = if for_write {
            crate::content_presence::LooseDependencyBatch::for_write(&root, self.write_durability())
        } else {
            crate::content_presence::LooseDependencyBatch::new(&root)
        };
        Self::check_loose_manifest(id, manifest, &mut evidence)
    }

    pub(crate) fn check_loose_manifest(
        id: ContentId,
        manifest: &ContentChunkManifestRecord,
        evidence: &mut crate::content_presence::LooseDependencyBatch<'_>,
    ) -> Result<(), ContentStoreError> {
        manifest
            .validate()
            .map_err(|error| ContentStoreError::InvalidFormat {
                id,
                reason: error.to_string(),
            })?;
        let mut chunks = ManifestChunks::new(id, manifest.clone());
        let mut hasher = ContentId::hasher();
        let evidence = std::cell::RefCell::new(evidence);
        let read = |piece, max| {
            crate::content_store::resolve_delta_chain(piece, max, |id| {
                evidence.borrow_mut().read(id)
            })
            .map(VerifiedContent::into_inner)
        };
        loop {
            if chunks.chunks.len() == 0 {
                evidence.borrow_mut().finish_window()?;
            }
            let Some(chunk) = chunks.next(read)? else {
                break;
            };
            let bytes = read(chunk.id, chunk.length as usize)?;
            hash_chunk(id, &mut hasher, chunk, &bytes)?;
        }
        check_digest(id, hasher)
    }

    pub(crate) fn verify_with_loose_evidence(
        id: ContentId,
        stored: crate::content_store::StoredContent,
        evidence: &mut crate::content_presence::LooseDependencyBatch<'_>,
    ) -> Result<(), ContentStoreError> {
        let first = match stored {
            crate::content_store::StoredContent::Envelope(header, payload)
                if header.codec == crate::codec::Codec::Chunked =>
            {
                let manifest = crate::content_stream::chunk_manifest(id, header, payload)?;
                return Self::check_loose_manifest(id, &manifest, evidence);
            }
            stored => std::cell::Cell::new(Some(stored)),
        };
        let evidence = std::cell::RefCell::new(evidence);
        crate::content_store::resolve_delta_chain(id, usize::MAX, |id| {
            first
                .take()
                .map_or_else(|| evidence.borrow_mut().read(id), Ok)
        })
        .map(drop)
    }

    fn checked_root(
        &self,
        id: ContentId,
        stored: crate::content_store::StoredContent,
        epoch: &CheckedContentEpoch,
    ) -> Result<Option<ContentChunkManifestRecord>, ContentStoreError> {
        let stored = match stored {
            crate::content_store::StoredContent::Envelope(header, payload)
                if header.codec == crate::codec::Codec::Chunked =>
            {
                return crate::content_stream::chunk_manifest(id, header, payload).map(Some);
            }
            stored => stored,
        };
        let first = std::cell::Cell::new(Some(stored));
        crate::content_store::resolve_delta_chain(id, usize::MAX, |id| {
            first
                .take()
                .map_or_else(|| self.checked_stored(id, epoch), Ok)
        })?;
        Ok(None)
    }

    pub(crate) fn verify_checked_record(
        id: ContentId,
        stored: crate::content_store::StoredContent,
        fetch: impl Fn(ContentId) -> Result<crate::content_store::StoredContent, ContentStoreError>,
    ) -> Result<(), ContentStoreError> {
        let first = match stored {
            crate::content_store::StoredContent::Envelope(header, payload)
                if header.codec == crate::codec::Codec::Chunked =>
            {
                let manifest = crate::content_stream::chunk_manifest(id, header, payload)?;
                let mut chunks = ManifestChunks::new(id, manifest);
                let mut hasher = ContentId::hasher();
                let read = |piece, max| {
                    crate::content_store::resolve_delta_chain(piece, max, &fetch)
                        .map(VerifiedContent::into_inner)
                };
                while let Some(chunk) = chunks.next(read)? {
                    let bytes = read(chunk.id, chunk.length as usize)?;
                    hash_chunk(id, &mut hasher, chunk, &bytes)?;
                }
                return check_digest(id, hasher);
            }
            stored => std::cell::Cell::new(Some(stored)),
        };
        crate::content_store::resolve_delta_chain(id, usize::MAX, |id| {
            first.take().map_or_else(|| fetch(id), Ok)
        })
        .map(drop)
    }

    /// Authenticates an existing write destination and its dependencies, or
    /// returns false when the root is absent. Missing dependencies are errors.
    pub fn verify_present_for_write(&self, id: ContentId) -> Result<bool, ContentStoreError> {
        let destination = self.write_destination();
        if let Some(backend) = destination.write_backend()? {
            // Qualification distinguishes an absent root from a missing
            // dependency and binds the packed root and its dependencies to one
            // catalog generation.
            let mut proven = std::collections::HashSet::new();
            backend.settled()?.qualify_block(&[id], true, &mut proven)?;
            return Ok(proven.contains(&id));
        }
        let epoch = CheckedContentEpoch::default();
        let stored = match destination.checked_stored(id, &epoch) {
            Ok(stored) => stored,
            Err(ContentStoreError::Missing(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        if let Some(manifest) = destination.checked_root(id, stored, &epoch)? {
            destination.check_manifest_checked(id, &manifest, &epoch, false)?;
        }
        Ok(true)
    }

    fn check_manifest_with(
        &self,
        id: ContentId,
        manifest: &ContentChunkManifestRecord,
        mut read: impl FnMut(ContentId, usize) -> Result<Vec<u8>, ContentStoreError>,
    ) -> Result<(), ContentStoreError> {
        let mut hasher = ContentId::hasher();
        let mut chunks = ManifestChunks::new(id, manifest.clone());
        while let Some(chunk) = chunks.next(&mut read)? {
            let bytes = read(chunk.id, chunk.length as usize)?;
            hash_chunk(id, &mut hasher, chunk, &bytes)?;
        }
        check_digest(id, hasher)
    }

    /// Reads `id` and checks its bytes against its ID without returning them. A
    /// chunked blob is read a chunk at a time through [`Self::check_manifest`], so
    /// at most one chunk is held; a blob stored whole is read whole.
    pub fn verify(&self, id: ContentId) -> Result<(), ContentStoreError> {
        match self.chunk_manifest(id)? {
            Some(manifest) => self.check_manifest(id, &manifest),
            None => self.get_verified(id).map(drop),
        }
    }

    /// Confirms `id` is stored and readable without returning its bytes. A blob
    /// stored whole is read and checked against its ID. A chunked blob's manifest
    /// and parts are read and every chunk they name looked up, without reading the
    /// chunks: each was checked against its ID when it was stored, and the manifest
    /// against the blob's. This is no publication evidence: a transition's added content
    /// is qualified again, chunks included, before a head names it.
    pub fn confirm(&self, id: ContentId) -> Result<(), ContentStoreError> {
        let epoch = CheckedContentEpoch::default();
        let first = match self.checked_stored(id, &epoch) {
            Err(ContentStoreError::Missing(_)) if self.has_verified_input(id)? => return Ok(()),
            result => result?,
        };
        let Some(manifest) = self.checked_root(id, first, &epoch)? else {
            return Ok(());
        };
        confirm_manifest(
            id,
            manifest,
            |part, max| self.get_bounded_for_publication(part, max, &epoch),
            |ids| self.require_checked_presence(ids, &epoch),
        )
    }

    /// Fast read-side confirmation for semantic replay, including immutable
    /// bundle readers. This does not establish publication authority.
    pub(crate) fn confirm_readable(&self, id: ContentId) -> Result<(), ContentStoreError> {
        let Some(manifest) = self.chunk_manifest(id)? else {
            return self.get_verified(id).map(drop);
        };
        confirm_manifest(
            id,
            manifest,
            |part, max| self.get_bounded(part, max),
            |ids| self.require_observed(ids),
        )
    }
}

fn hash_chunk(
    id: ContentId,
    hasher: &mut blake3::Hasher,
    chunk: ContentChunkRecord,
    bytes: &[u8],
) -> Result<(), ContentStoreError> {
    if bytes.len() != chunk.length as usize {
        return Err(ContentStoreError::InvalidFormat {
            id,
            reason: format!("chunk {} is not as long as its manifest says", chunk.id),
        });
    }
    hasher.update(bytes);
    Ok(())
}

fn check_digest(id: ContentId, hasher: blake3::Hasher) -> Result<(), ContentStoreError> {
    let actual = ContentId::from_digest(*hasher.finalize().as_bytes());
    if actual != id {
        return Err(ContentStoreError::Corrupt {
            expected: id,
            actual,
        });
    }
    Ok(())
}

fn confirm_manifest(
    id: ContentId,
    manifest: ContentChunkManifestRecord,
    mut read_part: impl FnMut(ContentId, usize) -> Result<Vec<u8>, ContentStoreError>,
    mut confirm_chunks: impl FnMut(&[ContentId]) -> Result<(), ContentStoreError>,
) -> Result<(), ContentStoreError> {
    let mut chunks = ManifestChunks::new(id, manifest);
    let mut batch = Vec::with_capacity(CONFIRM_BATCH);
    while let Some(chunk) = chunks.next(&mut read_part)? {
        batch.push(chunk.id);
        if batch.len() == CONFIRM_BATCH {
            confirm_chunks(&batch)?;
            batch.clear();
        }
    }
    confirm_chunks(&batch)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u32 = 1 << 20;

    /// Chunks of one MiB with IDs from a counter: none ends a part early unless
    /// its ID says so.
    fn chunk(n: u64) -> ContentChunkRecord {
        ContentChunkRecord {
            id: ContentId::of(&n.to_le_bytes()),
            length: MIB,
        }
    }

    fn build(count: u64) -> (ContentChunkManifestRecord, Vec<Vec<u8>>) {
        let mut stored = Vec::new();
        let mut store = |content: VerifiedContent<&[u8]>| {
            stored.push(content.bytes().to_vec());
            Ok(())
        };
        let mut builder = ManifestBuilder::default();
        for n in 0..count {
            builder.push(chunk(n), &mut store).unwrap();
        }
        let manifest = builder.finish(count * u64::from(MIB), &mut store).unwrap();
        (manifest, stored)
    }

    #[test]
    fn a_blob_of_up_to_the_direct_limit_lists_its_chunks_and_stores_no_parts() {
        let (manifest, stored) = build(MAX_DIRECT_CONTENT_CHUNKS as u64);
        manifest.validate().unwrap();
        let ContentManifestEntries::Chunks(chunks) = &manifest.entries else {
            panic!("expected chunks");
        };
        assert_eq!(chunks.len(), MAX_DIRECT_CONTENT_CHUNKS);
        assert!(stored.is_empty());
    }

    #[test]
    fn a_longer_blob_lists_parts_that_hold_its_chunks_in_order() {
        let count = 40_000;
        let (manifest, stored) = build(count);
        manifest.validate().unwrap();
        let ContentManifestEntries::Parts(parts) = &manifest.entries else {
            panic!("expected parts");
        };
        assert_eq!(parts.len(), stored.len());
        let by_id: std::collections::HashMap<ContentId, &Vec<u8>> = stored
            .iter()
            .map(|bytes| (ContentId::of(bytes), bytes))
            .collect();
        let mut walk = ManifestChunks::new(ContentId::of(b"blob"), manifest.clone());
        let mut n = 0;
        while let Some(next) = walk
            .next(|id, max| {
                let bytes = by_id[&id].to_vec();
                assert!(bytes.len() <= max);
                Ok(bytes)
            })
            .unwrap()
        {
            assert_eq!(next, chunk(n));
            n += 1;
        }
        assert_eq!(n, count);
        // Parts end where the rule says: none but the last below the fewest chunks.
        let sizes: Vec<u64> = parts
            .iter()
            .map(|part| part.length / u64::from(MIB))
            .collect();
        let (last, rest) = sizes.split_last().unwrap();
        assert!(*last >= 1);
        for &size in rest {
            assert!(
                (MIN_CONTENT_PART_CHUNKS as u64..=MAX_CONTENT_PART_CHUNKS as u64).contains(&size)
            );
        }
    }

    #[test]
    fn part_boundaries_are_pinned() {
        let (manifest, _) = build(40_000);
        let ContentManifestEntries::Parts(parts) = manifest.entries else {
            panic!("expected parts");
        };
        let sizes: Vec<u64> = parts
            .iter()
            .map(|part| part.length / u64::from(MIB))
            .collect();
        assert_eq!(
            sizes,
            [14_212, 5_990, 2_249, 1_640, 2_902, 1_301, 3_978, 7_728]
        );
    }

    #[test]
    fn an_insertion_changes_only_the_parts_around_it() {
        let ids = |manifest: &ContentChunkManifestRecord| match &manifest.entries {
            ContentManifestEntries::Parts(parts) => {
                parts.iter().map(|part| part.id).collect::<Vec<_>>()
            }
            ContentManifestEntries::Chunks(_) => panic!("expected parts"),
        };
        let (before, _) = build(40_000);
        let mut store = |_: VerifiedContent<&[u8]>| Ok(());
        let mut builder = ManifestBuilder::default();
        for n in 0..40_000 {
            if n == 20_000 {
                builder.push(chunk(1_000_000), &mut store).unwrap();
            }
            builder.push(chunk(n), &mut store).unwrap();
        }
        let after = builder.finish(40_001 * u64::from(MIB), &mut store).unwrap();
        let (before, after) = (ids(&before), ids(&after));
        let shared = after.iter().filter(|id| before.contains(id)).count();
        assert!(
            shared + 2 >= before.len(),
            "{shared} of {} parts shared",
            before.len()
        );
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod write_dependency_batch_tests {
    use futures::executor::block_on;
    use wheat_core::{
        FileKind, FileValue, MIN_CONTENT_CHUNK_BYTES, Repository, RepositoryEnvelopeRecord, Tree,
        ViewLabelManifestRecord,
    };

    use super::*;
    use crate::publication_fault::capture;
    use crate::{
        ImmutableObjectStore, LooseObjectStore, PendingPublications, RepositoryReader,
        RepositoryStage, SeparateRepositoryStore,
    };

    fn device_flushes(sites: &[&str]) -> usize {
        sites
            .iter()
            .filter(|&&site| site == "durability.device-flush")
            .count()
    }

    #[test]
    fn publication_reads_the_loose_chunks_confirming_only_looks_up() {
        let temp = tempfile::tempdir().unwrap();
        let store = ContentStore::new(temp.path().join("content"));
        // One byte past the longest blob stored whole.
        let mut bytes = vec![0xa5; wheat_core::CHUNKED_CONTENT_THRESHOLD as usize + 1];
        for (key, chunk) in (0..).zip(bytes.chunks_mut(MIN_CONTENT_CHUNK_BYTES as usize)) {
            chunk[0] = key;
        }
        let chunks: Vec<_> = bytes
            .chunks(MIN_CONTENT_CHUNK_BYTES as usize)
            .map(|chunk| ContentChunkRecord {
                id: store.put(chunk).unwrap(),
                length: u32::try_from(chunk.len()).unwrap(),
            })
            .collect();
        let id = ContentId::of(&bytes);
        let manifest = ContentChunkManifestRecord {
            logical_length: bytes.len() as u64,
            entries: ContentManifestEntries::Chunks(chunks.clone()),
        };
        store.put_checked_manifest(id, &manifest).unwrap();
        store
            .require_publication_closure(&[id], false, false)
            .unwrap();

        std::fs::copy(store.path(chunks[1].id), store.path(chunks[0].id)).unwrap();
        store.confirm(id).unwrap();
        assert!(matches!(
            store.require_publication_closure(&[id], false, false),
            Err(ContentStoreError::Corrupt { expected, .. }) if expected == chunks[0].id
        ));
    }

    #[tokio::test]
    async fn manifest_write_and_publication_checks_batch_unique_loose_dependencies() {
        const UNIQUE_CHUNKS: usize = 65;
        const CHUNK_COUNT: usize = 4 * UNIQUE_CHUNKS;
        const FLUSH_BUDGET: usize = UNIQUE_CHUNKS.div_ceil(32);

        let temp = tempfile::tempdir().unwrap();
        let store = ContentStore::new(temp.path().join("content"));
        let mut bytes = vec![0xa5; MIN_CONTENT_CHUNK_BYTES as usize];
        let pieces: Vec<_> = (0..UNIQUE_CHUNKS)
            .map(|key| {
                bytes[0] = u8::try_from(key).unwrap();
                ContentChunkRecord {
                    id: store.put(&bytes).unwrap(),
                    length: MIN_CONTENT_CHUNK_BYTES,
                }
            })
            .collect();

        let mut hasher = ContentId::hasher();
        let mut chunks = Vec::with_capacity(CHUNK_COUNT);
        // Mix repeats with new keys on both sides of batch boundaries. Batching
        // raw references before deduplication would still flush nine times.
        for key in 0..UNIQUE_CHUNKS {
            let previous = key.saturating_sub(1);
            for key in [key, previous, key, previous] {
                bytes[0] = u8::try_from(key).unwrap();
                hasher.update(&bytes);
                chunks.push(pieces[key]);
            }
        }
        let id = ContentId::from_digest(*hasher.finalize().as_bytes());
        let manifest = ContentChunkManifestRecord {
            logical_length: CHUNK_COUNT as u64 * u64::from(MIN_CONTENT_CHUNK_BYTES),
            entries: ContentManifestEntries::Chunks(chunks),
        };
        manifest.validate().unwrap();

        // Only count dependency checks, not installation of the chunks or
        // publication of the manifest itself.
        let (checked, sites) = capture(None, || store.check_manifest_for_write(id, &manifest));
        checked.unwrap();
        assert_eq!(
            device_flushes(&sites),
            FLUSH_BUDGET,
            "{CHUNK_COUNT} references name {UNIQUE_CHUNKS} unique chunks"
        );
        let envelope = crate::codec::encode_chunked_envelope(&manifest).unwrap();
        store.put_chunk_manifest(id, envelope).unwrap();

        // The aggregate names only the manifest. Keep its bytes and every
        // chunk loose; put the structural objects in the actual stage, then
        // move them to pending so both read paths exercise real overlays.
        let separate =
            SeparateRepositoryStore::new(LooseObjectStore::new(temp.path().join("objects")), store);
        let stage = RepositoryStage::new(&separate, 128, 1 << 20);
        let repository = Repository::new(Tree::from([(
            "file".into(),
            FileValue {
                content: id,
                kind: FileKind::Regular,
            },
        )]));
        let closure = repository.canonical_closure();
        assert_eq!(closure.required_content.len(), 1);
        assert!(closure.required_content.contains(&id));
        for object in closure.objects {
            stage.put_if_absent(object.id, &object.bytes).await.unwrap();
        }
        let labels = ViewLabelManifestRecord::new([("main", repository.base_view().id)]).unwrap();
        stage
            .put_if_absent(labels.id().into(), &labels.canonical_bytes())
            .await
            .unwrap();
        let envelope = RepositoryEnvelopeRecord {
            state: closure.state.id,
            labels: labels.id(),
        };
        let envelope_id = envelope.id();
        stage
            .put_if_absent(envelope_id.into(), &envelope.canonical_bytes())
            .await
            .unwrap();

        let reader = RepositoryReader::new(&stage, stage.content());
        let (checked, staged_sites) = capture(None, || {
            block_on(reader.validate_envelope_for_publication(envelope_id, |_| {}))
        });
        assert_eq!(checked.unwrap(), envelope);

        let mut pending = PendingPublications::default();
        pending.push(stage.take().await.unwrap());
        let view = pending.over(&stage);
        let reader = RepositoryReader::new(&view, view.content());
        let (checked, pending_sites) = capture(None, || {
            block_on(reader.validate_envelope_for_publication(envelope_id, |_| {}))
        });
        assert_eq!(checked.unwrap(), envelope);

        // Only verification is captured: no head initialization or install.
        // The manifest root shares the first barrier with its chunks; every
        // record is covered once per window, including all 65 unique chunks.
        assert_eq!(
            [
                device_flushes(&staged_sites),
                device_flushes(&pending_sites)
            ],
            [(1 + UNIQUE_CHUNKS).div_ceil(32); 2],
            "staged and pending publication verification of {CHUNK_COUNT} references to \
             {UNIQUE_CHUNKS} unique chunks"
        );
    }
}
