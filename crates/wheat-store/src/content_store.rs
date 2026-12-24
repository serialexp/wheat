//! Content retention facade and loose reference backend.
use std::{
    cell::Cell,
    collections::HashSet,
    ffi::OsStr,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
};

use thiserror::Error;
use wheat_core::{
    ContentChunkManifestRecord, ContentId, ContentMismatch, PhysicalContentGeneration,
    VerifiedContent,
};

use crate::{
    ContentObservation, ContentPresenceBatch, ContentPresenceProof, Durability, PublicationBarrier,
    codec, content_presence::PRESENCE_BATCH_KEYS, directory_fs::PrivateDirectory,
};

/// Content to store, with the content it is likely a small change of.
#[derive(Clone, Copy, Debug)]
pub struct ContentItem<'a> {
    pub content: VerifiedContent<&'a [u8]>,
    /// Content to try storing `content` as a delta against.
    pub base: Option<ContentId>,
}

impl<'a> ContentItem<'a> {
    #[must_use]
    pub fn new(content: VerifiedContent<&'a [u8]>, base: Option<ContentId>) -> Self {
        Self { content, base }
    }

    #[must_use]
    pub fn id(&self) -> ContentId {
        self.content.id()
    }

    #[must_use]
    pub fn bytes(&self) -> &'a [u8] {
        self.content.into_inner()
    }
}

/// Runs `work` on each of `items`, on up to `concurrency` threads at once, until
/// one fails.
fn in_parallel<T: Send>(
    items: impl IntoIterator<Item = T>,
    concurrency: usize,
    work: impl Fn(T) -> Result<(), ContentStoreError> + Sync,
) -> Result<(), ContentStoreError> {
    let (sender, receiver) = mpsc::channel();
    let mut count = 0;
    for item in items {
        sender.send(item).expect("receiver remains alive");
        count += 1;
    }
    drop(sender);
    let workers = concurrency.max(1).min(count);
    let receiver = Mutex::new(receiver);
    thread::scope(|scope| {
        let handles = (0..workers)
            .map(|_| {
                scope.spawn(|| -> Result<(), ContentStoreError> {
                    loop {
                        let next = receiver.lock().expect("worker mutex poisoned").recv();
                        let Ok(item) = next else {
                            return Ok(());
                        };
                        work(item)?;
                    }
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().expect("content worker panicked")?;
        }
        Ok(())
    })
}

pub(crate) fn codec_error(
    id: ContentId,
    max: usize,
    error: codec::CodecError,
) -> ContentStoreError {
    match error {
        codec::CodecError::ReadLimit { logical, .. } => ContentStoreError::TooLarge {
            id,
            max,
            minimum: logical,
        },
        codec::CodecError::HardLimit => ContentStoreError::TooLarge {
            id,
            max,
            minimum: codec::HARD_LOGICAL_RECORD_BYTES.saturating_add(1),
        },
        codec::CodecError::Format(_)
        | codec::CodecError::Unknown(_)
        | codec::CodecError::Zstd(_)
        | codec::CodecError::Delta(_) => ContentStoreError::InvalidFormat {
            id,
            reason: error.to_string(),
        },
    }
}

pub(crate) fn envelope_file_error(
    id: ContentId,
    error: codec::EnvelopeFileError,
) -> ContentStoreError {
    match error {
        codec::EnvelopeFileError::Codec(error) => codec_error(id, usize::MAX, error),
        codec::EnvelopeFileError::Changed => ContentStoreError::Changed { id },
        codec::EnvelopeFileError::Io(error) => ContentStoreError::Io(error),
    }
}

/// Maximum number of delta links to follow before giving up.
pub(crate) const MAX_DELTA_CHAIN_DEPTH: usize = 16;

#[derive(Debug, Error)]
pub enum ContentStoreError {
    #[error("content {0} is missing")]
    Missing(ContentId),
    #[error("content {expected} failed integrity verification (found {actual})")]
    Corrupt {
        expected: ContentId,
        actual: ContentId,
    },
    #[error("content {id} changed while it was being read")]
    Changed { id: ContentId },
    #[error("content {id} has an invalid physical envelope: {reason}")]
    InvalidFormat { id: ContentId, reason: String },
    #[error("content {id} is at least {minimum} bytes, exceeding the read limit of {max} bytes")]
    TooLarge {
        id: ContentId,
        max: usize,
        /// A trustworthy lower bound derived before rejecting the read.
        minimum: usize,
    },
    #[error("content store I/O failed")]
    Io(#[from] io::Error),
    #[error("content {id} exceeds delta chain depth limit of {MAX_DELTA_CHAIN_DEPTH}")]
    DeltaChainTooDeep { id: ContentId },
    #[error("content {id} delta resolution failed: {reason}")]
    DeltaResolution { id: ContentId, reason: String },
    /// A stream held more bytes than the length it was expected to have.
    #[error("streamed content is longer than the expected {expected} bytes")]
    LongerThanExpected { expected: u64 },
    /// A stream ended before the length it was expected to have.
    #[error("streamed content is {actual} bytes, not the expected {expected}")]
    ShorterThanExpected { expected: u64, actual: u64 },
    /// A stream's bytes do not have the SHA-256 digest they were expected to have.
    #[error(
        "streamed content has SHA-256 {}, not the expected {}",
        hex::encode(.actual),
        hex::encode(.expected)
    )]
    Sha256Mismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
}

impl From<ContentMismatch> for ContentStoreError {
    fn from(mismatch: ContentMismatch) -> Self {
        Self::Corrupt {
            expected: mismatch.claimed,
            actual: mismatch.actual,
        }
    }
}

/// One content record as a backend holds it.
#[derive(Debug)]
pub(crate) enum StoredContent {
    /// Logical bytes the backend checked against their ID as it read them, which
    /// nothing above needs to hash again.
    Verified(VerifiedContent),
    /// An envelope's header and stored payload, which only resolving it authenticates.
    Envelope(codec::EnvelopeHeader, Vec<u8>),
}

impl StoredContent {
    pub(crate) fn logical_length(&self) -> u64 {
        match self {
            Self::Verified(content) => content.len() as u64,
            Self::Envelope(header, _) => header.logical_length,
        }
    }

    /// The bytes read for this record: the content, or the envelope's payload.
    pub(crate) fn stored_length(&self) -> usize {
        match self {
            Self::Verified(content) => content.len(),
            Self::Envelope(_, payload) => payload.len(),
        }
    }
}

impl From<(codec::EnvelopeHeader, Vec<u8>)> for StoredContent {
    fn from((header, stored): (codec::EnvelopeHeader, Vec<u8>)) -> Self {
        Self::Envelope(header, stored)
    }
}

/// One checked walk's packed authority. Unset until its first packed catalog
/// admission; backends without a physical content generation leave it unset.
///
/// Every window that reads a dependency of one record (its manifest, parts, chunks
/// and delta bases) binds the same epoch, and a window that finds another generation
/// refuses with `WouldBlock`. The generation is enough, because nothing else removes
/// content from a packed store:
///
/// - Only a repack drops a content record from a segment or retires loose content, and
///   only what its new generation holds. It installs that generation in the same head.
/// - A pool sweep rewrites segments but copies every content record. It leaves loose
///   content and the generation alone, so a dependency found before it is still there
///   after it, at a place the next window looks up afresh.
/// - Appends and seals only add.
///
/// A generation is named by its number, which only grows, and its manifest's digest, so
/// an equal epoch is the same content. Metadata has no such property: a sweep drops it.
/// Structural admission therefore binds the catalog's representation epoch instead.
pub(crate) type CheckedContentEpoch = Cell<Option<PhysicalContentGeneration>>;

pub(crate) trait ContentWriteBackend: ContentReadBackend {
    fn put_many(&self, contents: &[VerifiedContent<&[u8]>]) -> Result<(), ContentStoreError>;

    /// The durably settled view of this backend, or an error while what it holds may
    /// not have reached media. Nothing else admits or qualifies its content.
    fn settled(&self) -> Result<Box<dyn SettledContentBackend + '_>, ContentStoreError>;

    fn can_reuse_unpublished(&self, _id: ContentId) -> Result<bool, ContentStoreError> {
        Err(deferred_backend_authority_error())
    }

    /// A checked read for the writer that owns this backend. It vouches for the
    /// record's bytes, not for their durability.
    fn get_checked_stored_for_write(
        &self,
        id: ContentId,
        epoch: &CheckedContentEpoch,
    ) -> Result<StoredContent, ContentStoreError>;

    fn put_raw_envelopes(
        &self,
        _envelopes: &[(ContentId, Vec<u8>)],
    ) -> Result<(), ContentStoreError> {
        Err(ContentStoreError::Io(io::Error::other(
            "put_raw_envelopes not supported by this backend",
        )))
    }

    fn supports_raw_envelopes(&self) -> bool {
        false
    }
}

/// Content whose files are all durable: what a published head may depend on. See
/// [`ContentWriteBackend::settled`].
pub(crate) trait SettledContentBackend {
    fn get_checked_stored(
        &self,
        id: ContentId,
        epoch: &CheckedContentEpoch,
    ) -> Result<StoredContent, ContentStoreError>;

    fn prove_present_block(
        &self,
        ids: &[ContentId],
        proven: &mut HashSet<ContentId>,
        epoch: &CheckedContentEpoch,
    ) -> Result<(), ContentStoreError>;

    fn qualify_block(
        &self,
        ids: &[ContentId],
        authenticate: bool,
        proven: &mut HashSet<ContentId>,
    ) -> Result<(), ContentStoreError> {
        let epoch = CheckedContentEpoch::default();
        if !authenticate {
            return self.prove_present_block(ids, proven, &epoch);
        }
        for &id in ids {
            if proven.contains(&id) {
                continue;
            }
            let first = match self.get_checked_stored(id, &epoch) {
                Ok(stored) => stored,
                Err(ContentStoreError::Missing(_)) => continue,
                Err(error) => return Err(error),
            };
            ContentStore::verify_checked_record(id, first, |id| {
                self.get_checked_stored(id, &epoch)
            })?;
            proven.insert(id);
        }
        Ok(())
    }
}

pub(crate) trait ContentReadBackend: std::fmt::Debug + Send + Sync {
    /// Whether the stage owns verified input to write on flush; not a presence proof.
    fn has_verified_input(&self, _id: ContentId) -> Result<bool, ContentStoreError> {
        Ok(false)
    }

    /// The content's record as stored: bytes the backend verified as it read them, or
    /// an envelope for `resolve_delta_chain` to resolve.
    fn get_stored(&self, id: ContentId) -> Result<StoredContent, ContentStoreError>;

    /// The content's logical length from stored metadata (see
    /// [`ContentStore::logical_length`]). The default reads the stored record without
    /// decoding it; backends that index lengths answer without reading the payload.
    fn logical_length(&self, id: ContentId) -> Result<u64, ContentStoreError> {
        self.get_stored(id).map(|stored| stored.logical_length())
    }

    /// Which of `candidates` are stored, when the backend answers that better than
    /// one [`ContentStore::observed_contains`] after another; `None` when it does not.
    fn existing_ids(
        &self,
        candidates: &[ContentId],
    ) -> Option<Result<HashSet<ContentId>, ContentStoreError>> {
        let _ = candidates;
        None
    }

    /// What each of `ids`'s stored records refers to, in order, when the backend
    /// answers that with less than reading each whole record; `None` when it does
    /// not.
    fn references_many(
        &self,
        ids: &[ContentId],
    ) -> Option<Result<Vec<crate::RecordReferences>, ContentStoreError>> {
        let _ = ids;
        None
    }
}

/// Iteratively resolve a content delta chain and verify the final ContentId.
///
/// `fetch` reads the stored record of a given ContentId. The delta chain is followed
/// until a record that is not a delta, then patches are applied in reverse
/// (base → target) to reconstruct the requested content. A record the backend
/// verified as it read it is not hashed again; every other one is.
///
/// The `max` bound applies only to the final reconstructed output.
///
/// A chunked blob that fits `max` is assembled from its chunks, each resolved and
/// verified on its own, and then verified whole. A chunked blob is never a delta's
/// base.
pub(crate) fn resolve_delta_chain(
    id: ContentId,
    max: usize,
    fetch: impl Fn(ContentId) -> Result<StoredContent, ContentStoreError>,
) -> Result<VerifiedContent, ContentStoreError> {
    resolve(id, max, MAX_DELTA_CHAIN_DEPTH, &fetch)
}

/// [`resolve_delta_chain`] with `fetch` behind a reference, so assembling a chunked
/// blob can resolve its chunks with it.
fn resolve(
    id: ContentId,
    max: usize,
    max_depth: usize,
    fetch: &dyn Fn(ContentId) -> Result<StoredContent, ContentStoreError>,
) -> Result<VerifiedContent, ContentStoreError> {
    use crate::delta;

    // Each link carries the ID and envelope-declared target length that must be
    // authenticated after applying its patch. Ancestor bases may legitimately
    // exceed the caller's final-output bound, but no record may exceed the hard
    // logical-record limit.
    let mut chain: Vec<(ContentId, usize, Vec<u8>)> = Vec::new();
    let mut current_id = id;

    for depth in 0..=max_depth {
        let stored = fetch(current_id)?;
        let decode_max = if depth == 0 {
            max.min(codec::HARD_LOGICAL_RECORD_BYTES)
        } else {
            codec::HARD_LOGICAL_RECORD_BYTES
        };
        let logical_length =
            usize::try_from(stored.logical_length()).map_err(|_| ContentStoreError::TooLarge {
                id: current_id,
                max: decode_max,
                minimum: codec::HARD_LOGICAL_RECORD_BYTES.saturating_add(1),
            })?;
        if logical_length > decode_max {
            return Err(ContentStoreError::TooLarge {
                id: current_id,
                max: decode_max,
                minimum: logical_length,
            });
        }

        let base = match stored {
            StoredContent::Verified(content) => content,
            StoredContent::Envelope(header, payload) => {
                match codec::decode_payload(
                    header.codec,
                    payload,
                    header.logical_length,
                    decode_max,
                )
                .map_err(|e| codec_error(current_id, decode_max, e))?
                {
                    // The terminal base is content-addressed too. Verify it before
                    // trusting it as input to any patch in the chain.
                    codec::DecodedPayload::Content(bytes) => {
                        VerifiedContent::check(current_id, bytes)?
                    }
                    codec::DecodedPayload::Delta { base_id, patch, .. } => {
                        if depth == max_depth {
                            return Err(ContentStoreError::DeltaChainTooDeep { id });
                        }
                        chain.push((current_id, logical_length, patch));
                        current_id = base_id;
                        continue;
                    }
                    codec::DecodedPayload::Chunked(manifest) => {
                        if depth != 0 {
                            return Err(ContentStoreError::DeltaResolution {
                                id: chain.last().map_or(id, |link| link.0),
                                reason: "a delta's base is chunked".into(),
                            });
                        }
                        return assemble_chunks(id, manifest, fetch);
                    }
                }
            }
        };

        let mut result = base;
        for (link_index, (target_id, expected_size, patch)) in chain.iter().rev().enumerate() {
            let result_limit = if link_index + 1 == chain.len() {
                max.min(codec::HARD_LOGICAL_RECORD_BYTES)
            } else {
                codec::HARD_LOGICAL_RECORD_BYTES
            };
            let bytes = delta::apply_delta(result.bytes(), patch, *expected_size, result_limit)
                .map_err(|e| ContentStoreError::DeltaResolution {
                    id: *target_id,
                    reason: e.to_string(),
                })?;
            result = VerifiedContent::check(*target_id, bytes)?;
        }
        return Ok(result);
    }

    unreachable!("bounded delta-chain loop always returns")
}

/// A chunked blob's bytes, read chunk by chunk, verified whole. The caller has
/// checked the blob fits its bound.
fn assemble_chunks(
    id: ContentId,
    manifest: ContentChunkManifestRecord,
    fetch: &dyn Fn(ContentId) -> Result<StoredContent, ContentStoreError>,
) -> Result<VerifiedContent, ContentStoreError> {
    let length =
        usize::try_from(manifest.logical_length).map_err(|_| ContentStoreError::TooLarge {
            id,
            max: usize::MAX,
            minimum: usize::MAX,
        })?;
    let mut bytes = Vec::with_capacity(length);
    let mut chunks = crate::content_manifest::ManifestChunks::new(id, manifest);
    while let Some(chunk) = chunks
        .next(|part, max| Ok(resolve(part, max, MAX_DELTA_CHAIN_DEPTH, fetch)?.into_inner()))?
    {
        let content = resolve(
            chunk.id,
            chunk.length as usize,
            MAX_DELTA_CHAIN_DEPTH,
            fetch,
        )?;
        if content.len() != chunk.length as usize {
            return Err(ContentStoreError::InvalidFormat {
                id,
                reason: format!("chunk {} is not as long as its manifest says", chunk.id),
            });
        }
        bytes.extend_from_slice(content.bytes());
    }
    Ok(VerifiedContent::check(id, bytes)?)
}

#[derive(Clone, Debug)]
enum WriteTarget {
    Loose,
    Backend(Arc<dyn ContentWriteBackend>),
    ReadOnly,
    Overlay(Arc<ContentStore>),
}

#[derive(Clone, Debug)]
pub struct ContentStore {
    root: PathBuf,
    held_parent: Option<(Arc<PrivateDirectory>, &'static OsStr)>,
    backend: Option<Arc<dyn ContentReadBackend>>,
    target: WriteTarget,
    durability: Durability,
    terminal_loose_flush: bool,
}

impl ContentStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_durability(root, Durability::Durable)
    }

    #[must_use]
    pub fn with_durability(root: impl Into<PathBuf>, durability: Durability) -> Self {
        Self {
            root: root.into(),
            held_parent: None,
            backend: None,
            target: WriteTarget::Loose,
            durability,
            terminal_loose_flush: true,
        }
    }

    pub(crate) fn with_held_parent(
        root: PathBuf,
        parent: Arc<PrivateDirectory>,
        leaf: &'static OsStr,
        durability: Durability,
    ) -> Self {
        Self {
            root,
            held_parent: Some((parent, leaf)),
            backend: None,
            target: WriteTarget::Loose,
            durability,
            terminal_loose_flush: true,
        }
    }

    /// The packed writer supplies a single device barrier after all shard
    /// syncs and before catalog settlement. Retain the per-file data syncs.
    pub(crate) fn group_terminal_loose_flush(mut self) -> Self {
        self.terminal_loose_flush = false;
        self
    }

    pub(crate) fn with_backend<B: ContentWriteBackend + 'static>(
        root: PathBuf,
        backend: Arc<B>,
        durability: Durability,
    ) -> Self {
        Self {
            root,
            held_parent: None,
            backend: Some(backend.clone()),
            target: WriteTarget::Backend(backend),
            durability,
            terminal_loose_flush: true,
        }
    }

    pub(crate) fn with_read_backend(
        root: PathBuf,
        backend: Arc<dyn ContentReadBackend>,
        durability: Durability,
    ) -> Self {
        Self {
            root,
            held_parent: None,
            backend: Some(backend),
            target: WriteTarget::ReadOnly,
            durability,
            terminal_loose_flush: true,
        }
    }

    pub(crate) fn overlaid(&self, backend: Arc<dyn ContentReadBackend>) -> Self {
        let mut view = Self::with_read_backend(self.root.clone(), backend, self.durability);
        view.target = WriteTarget::Overlay(match &self.target {
            WriteTarget::Overlay(destination) => destination.clone(),
            _ => Arc::new(self.clone()),
        });
        view
    }

    fn overlay_destination(&self) -> Option<&Self> {
        match &self.target {
            WriteTarget::Overlay(destination) => Some(destination),
            _ => None,
        }
    }

    pub(crate) fn write_backend(
        &self,
    ) -> Result<Option<&dyn ContentWriteBackend>, ContentStoreError> {
        match &self.write_destination().target {
            WriteTarget::Backend(backend) => Ok(Some(backend.as_ref())),
            WriteTarget::Loose => Ok(None),
            WriteTarget::ReadOnly => {
                Err(io::Error::new(io::ErrorKind::Unsupported, "read-only content view").into())
            }
            WriteTarget::Overlay(_) => unreachable!("flattened at construction"),
        }
    }

    pub(crate) fn has_verified_input(&self, id: ContentId) -> Result<bool, ContentStoreError> {
        match &self.backend {
            Some(backend) => backend.has_verified_input(id),
            None => Ok(false),
        }
    }

    /// Observes visible metadata without authorizing a write or dependency.
    #[must_use]
    pub fn observe(&self) -> ContentObservation<'_> {
        ContentObservation(self)
    }

    /// Establishes that this store can acknowledge `id` without writing new bytes.
    /// `None` is not evidence; a pending owner or operational error is returned.
    pub fn prove_present(
        &self,
        id: ContentId,
    ) -> Result<Option<ContentPresenceProof>, ContentStoreError> {
        self.prove_present_many(&[id]).map(|batch| batch.proof(id))
    }

    /// Establishes write authority for each existing key using bounded blocks.
    /// Returns no proofs on error, including an already visible pending key.
    pub fn prove_present_many(
        &self,
        ids: &[ContentId],
    ) -> Result<ContentPresenceBatch, ContentStoreError> {
        self.write_destination().qualify_ids(ids, false)
    }

    /// Publication validation may conditionally rely on verified provisional
    /// roots; callers must write and seal the stage before changing a real head.
    pub(crate) fn require_publication_closure(
        &self,
        ids: &[ContentId],
        authenticate: bool,
        allow_provisional: bool,
    ) -> Result<(), ContentStoreError> {
        let witness = self.qualify_ids(ids, authenticate)?;
        for &id in ids {
            if witness.proof(id).is_none() && !(allow_provisional && self.has_verified_input(id)?) {
                return Err(ContentStoreError::Missing(id));
            }
        }
        Ok(())
    }

    pub(crate) fn missing_arrival_pieces(
        &self,
        ids: &[ContentId],
    ) -> Result<Vec<ContentId>, ContentStoreError> {
        let mut candidates = Vec::new();
        for &id in ids {
            if !self.has_verified_input(id)? {
                candidates.push(id);
            }
        }
        let present = self.prove_present_many(&candidates)?;
        candidates.retain(|&id| present.proof(id).is_none());
        Ok(candidates)
    }

    fn qualify_ids(
        &self,
        ids: &[ContentId],
        authenticate: bool,
    ) -> Result<ContentPresenceBatch, ContentStoreError> {
        let destination = self.write_destination();
        let mut proven = HashSet::with_capacity(ids.len());
        if ids.is_empty() {
            return Ok(ContentPresenceBatch::checked(proven));
        }
        if let Some(backend) = destination.write_backend()? {
            let backend = backend.settled()?;
            for block in ids.chunks(PRESENCE_BATCH_KEYS) {
                backend.qualify_block(block, authenticate, &mut proven)?;
            }
        } else if let Some(root) = destination.loose_dependency_root()? {
            let mut evidence = crate::content_presence::LooseDependencyBatch::new(&root);
            for block in ids.chunks(PRESENCE_BATCH_KEYS) {
                for &id in block {
                    if proven.contains(&id) {
                        continue;
                    }
                    let stored = match evidence.read(id) {
                        Ok(stored) => stored,
                        Err(ContentStoreError::Missing(_)) => continue,
                        Err(error) => return Err(error),
                    };
                    Self::verify_with_loose_evidence(id, stored, &mut evidence)?;
                    proven.insert(id);
                }
                evidence.finish_window()?;
            }
        }
        Ok(ContentPresenceBatch::checked(proven))
    }

    /// The stored record of `id`: content its backend verified, or an envelope.
    pub(crate) fn stored(&self, id: ContentId) -> Result<StoredContent, ContentStoreError> {
        match &self.backend {
            Some(backend) => backend.get_stored(id),
            None => self.read_local_raw_envelope(id).map(StoredContent::from),
        }
    }

    /// Whether [`Self::put_raw_envelope`] can store delta envelopes here.
    pub(crate) fn supports_raw_envelopes(&self) -> bool {
        self.write_backend()
            .is_ok_and(|backend| backend.is_none_or(|backend| backend.supports_raw_envelopes()))
    }

    #[tracing::instrument(name = "content_put", level = "debug", skip_all, fields(bytes = bytes.len()))]
    pub fn put(&self, bytes: &[u8]) -> Result<ContentId, ContentStoreError> {
        let content = VerifiedContent::new(bytes);
        self.put_verified(content)?;
        Ok(content.id())
    }

    /// Retains verified content with bounded parallel durability work. Content over
    /// the chunking threshold is stored as chunks, one blob after another.
    pub fn put_many(
        &self,
        contents: &[VerifiedContent<&[u8]>],
        concurrency: usize,
    ) -> Result<(), ContentStoreError> {
        if let Some(destination) = self.overlay_destination() {
            return destination.put_many(contents, concurrency);
        }
        let mut deduplicated = std::collections::BTreeMap::new();
        for content in contents {
            if is_chunked(content.len()) {
                self.put_chunked(*content)?;
            } else {
                deduplicated.insert(content.id(), *content);
            }
        }
        if deduplicated.is_empty() {
            return Ok(());
        }
        if let Some(backend) = self.write_backend()? {
            return backend.put_many(&deduplicated.into_values().collect::<Vec<_>>());
        }
        let root = self.open_write_root()?;
        in_parallel(deduplicated.into_values(), concurrency, |content| {
            self.put_whole_in(&root, content)
        })
    }

    /// Store content with an optional delta base hint.
    ///
    /// If `base_id` refers to content already in this store, and a delta
    /// against it is smaller than the raw content, stores the delta envelope
    /// instead. Otherwise falls back to raw storage.
    pub fn put_with_base(
        &self,
        content: VerifiedContent<&[u8]>,
        base_id: ContentId,
    ) -> Result<(), ContentStoreError> {
        if let Some(destination) = self.overlay_destination() {
            return destination.put_with_base(content, base_id);
        }
        let id = content.id();
        // An existing local target may have a failed namespace barrier. Use
        // the supplied verified bytes to authenticate and settle it.
        if !self.must_replay_loose_dependencies() && self.can_reuse_for_write(id)? {
            return Ok(());
        }
        match self.delta_envelope(id, content.bytes(), base_id)? {
            Some(envelope) => self.put_raw_envelope(id, envelope),
            None => self.put_verified(content),
        }
    }

    /// The delta envelope storing `bytes` (whose ID is `id`) against `base_id`, or
    /// `None` when they should be stored whole: the backend takes no envelopes, the
    /// base is missing or at the end of a full chain, or no delta is smaller.
    pub(crate) fn delta_envelope(
        &self,
        id: ContentId,
        bytes: &[u8],
        base_id: ContentId,
    ) -> Result<Option<Vec<u8>>, ContentStoreError> {
        if !self.supports_raw_envelopes() {
            return Ok(None);
        }
        if is_chunked(bytes.len()) {
            return Ok(None);
        }
        let destination = self.write_destination();
        // Authenticate bytes and enforce the remaining depth budget in the
        // same walk. A new delta consumes one link; do not inspect an overlay
        // or fetch an admitted base a second time just to count its links.
        let epoch = CheckedContentEpoch::default();
        let base_bytes = match resolve(
            base_id,
            wheat_core::CHUNKED_CONTENT_THRESHOLD as usize,
            MAX_DELTA_CHAIN_DEPTH - 1,
            &|id| destination.checked_stored_for_write(id, &epoch),
        ) {
            Ok(base) => base,
            Err(
                ContentStoreError::Missing(_)
                | ContentStoreError::DeltaChainTooDeep { .. }
                | ContentStoreError::TooLarge { .. },
            ) => return Ok(None),
            Err(e) => return Err(e),
        };
        crate::delta::compute_delta(base_bytes.bytes(), bytes)
            .map(|patch| {
                codec::encode_delta_envelope(bytes.len(), base_id, &patch)
                    .map_err(|e| codec_error(id, usize::MAX, e))
            })
            .transpose()
    }

    /// Store content from a batch, with optional delta base hints.
    ///
    /// Items with a base hint attempt delta encoding; items without store raw, as
    /// does an item whose delta cannot be made (its base unreadable, say). The deltas
    /// are written together, as are the raw items.
    pub fn put_many_with_bases(
        &self,
        contents: &[ContentItem<'_>],
        concurrency: usize,
    ) -> Result<(), ContentStoreError> {
        if let Some(destination) = self.overlay_destination() {
            return destination.put_many_with_bases(contents, concurrency);
        }
        let mut raw_items = Vec::new();
        let mut deltas = Vec::new();
        let mut seen = HashSet::new();
        for item in contents {
            let id = item.id();
            let Some(base) = item.base else {
                raw_items.push(item.content);
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            if !self.must_replay_loose_dependencies() && self.can_reuse_for_write(id)? {
                continue;
            }
            match self.delta_envelope(id, item.bytes(), base) {
                Ok(Some(envelope)) => deltas.push((id, envelope)),
                Ok(None) | Err(_) => raw_items.push(item.content),
            }
        }
        self.put_raw_envelopes(&deltas, concurrency)?;
        self.put_many(&raw_items, concurrency)
    }

    /// Writes pre-encoded envelopes directly to the store, in one backend write or
    /// with up to `concurrency` local writes at once.
    pub(crate) fn put_raw_envelopes(
        &self,
        envelopes: &[(ContentId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ContentStoreError> {
        if let Some(destination) = self.overlay_destination() {
            return destination.put_raw_envelopes(envelopes, concurrency);
        }
        if envelopes.is_empty() {
            return Ok(());
        }
        if let Some(backend) = self.write_backend()? {
            return backend.put_raw_envelopes(envelopes);
        }
        let root = self.open_write_root()?;
        in_parallel(envelopes, concurrency, |(id, envelope)| {
            self.write_loose(&root, *id, None, || {
                Ok(std::borrow::Cow::Borrowed(envelope))
            })
        })
    }

    /// Write a pre-encoded envelope directly to the store.
    pub(crate) fn put_raw_envelope(
        &self,
        id: ContentId,
        envelope: Vec<u8>,
    ) -> Result<(), ContentStoreError> {
        if let Some(destination) = self.overlay_destination() {
            return destination.put_raw_envelope(id, envelope);
        }
        if let Some(backend) = self.write_backend()? {
            return backend.put_raw_envelopes(&[(id, envelope)]);
        }
        self.write_local_envelope(id, &envelope)
    }

    /// Writes `envelope` as the local file of `id`.
    fn write_local_envelope(
        &self,
        id: ContentId,
        envelope: &[u8],
    ) -> Result<(), ContentStoreError> {
        let root = self.open_write_root()?;
        self.write_loose(&root, id, None, || Ok(std::borrow::Cow::Borrowed(envelope)))
    }

    fn open_read_root(&self) -> io::Result<PrivateDirectory> {
        if let Some((parent, leaf)) = &self.held_parent {
            return parent.open_child(leaf);
        }
        PrivateDirectory::open(nonempty_path(&self.root), false)
    }

    fn open_write_root(&self) -> io::Result<PrivateDirectory> {
        if let Some((parent, leaf)) = &self.held_parent {
            return parent.provision_child(leaf, self.durability == Durability::Durable);
        }
        let path = nonempty_path(&self.root);
        if let (Some(parent), Some(name)) = (nonempty_parent(path), path.file_name()) {
            let parent = PrivateDirectory::open(parent, true)?;
            parent.provision_child(name, self.durability == Durability::Durable)
        } else {
            PrivateDirectory::open(path, false)
        }
    }

    fn write_loose<'a>(
        &self,
        root: &PrivateDirectory,
        id: ContentId,
        expected: Option<&[u8]>,
        encode: impl FnOnce() -> Result<std::borrow::Cow<'a, [u8]>, ContentStoreError>,
    ) -> Result<(), ContentStoreError> {
        self.write_loose_checked(
            root,
            id,
            |file| {
                if self.terminal_loose_flush {
                    self.verify_loose_incumbent(root, id, expected, file)
                } else if let Some(expected) = expected {
                    self.verify_existing(id, expected, file)
                } else {
                    // The packed backend owns this intent. Its published
                    // representations and dependency policy are not available
                    // through this internal loose-only writer.
                    Ok(())
                }
            },
            encode,
        )
    }

    fn write_loose_checked<'a>(
        &self,
        root: &PrivateDirectory,
        id: ContentId,
        check: impl FnOnce(&fs::File) -> Result<(), ContentStoreError>,
        encode: impl FnOnce() -> Result<std::borrow::Cow<'a, [u8]>, ContentStoreError>,
    ) -> Result<(), ContentStoreError> {
        let mut hex = [0; 64];
        hex::encode_to_slice(id.as_bytes(), &mut hex).expect("digest has fixed size");
        let hex = std::str::from_utf8(&hex).expect("hex is ASCII");
        let leaf = OsStr::new(&hex[2..]);
        let durable = self.durability == Durability::Durable;
        // Resync the root even on retries: a previous writer may have created
        // the shard but failed its directory barrier before acknowledging it.
        let shard = root.provision_child(OsStr::new(&hex[..2]), durable)?;
        let verify = |file: fs::File| {
            check(&file)?;
            if durable {
                self.finish_loose_namespace(
                    "store.loose-content.observed",
                    &file,
                    root,
                    &shard,
                    false,
                )?;
            }
            Ok(())
        };
        match shard.read_file(leaf) {
            Ok(file) => return verify(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        let encoded = encode()?;
        let name = format!(".{hex}.{}.tmp", uuid::Uuid::new_v4().simple());
        let temporary = OsStr::new(&name);
        let mut file = shard.create_file(temporary)?;
        let published = (|| -> io::Result<()> {
            file.write_all(&encoded)?;
            self.durability.sync_file(&file)?;
            shard.install(temporary, leaf)
        })();
        if let Err(error) = published {
            if error.kind() == io::ErrorKind::AlreadyExists {
                shard.unlink(temporary)?;
                return verify(shard.read_file(leaf)?);
            }
            let _ = shard.unlink(temporary);
            return Err(error.into());
        }
        if durable {
            self.finish_loose_namespace("store.loose-content.install", &file, root, &shard, true)?;
        }
        Ok(())
    }

    fn finish_loose_namespace(
        &self,
        site: &'static str,
        witness: &fs::File,
        root: &PrivateDirectory,
        shard: &PrivateDirectory,
        mutated: bool,
    ) -> io::Result<()> {
        let barrier = PublicationBarrier::new(site, witness)?;
        barrier.check_private_directory(root)?;
        if let Some((parent, _)) = &self.held_parent {
            barrier.check_private_directory(parent)?;
        }
        if !mutated {
            // A visible incumbent may have been installed by a deferred
            // writer. Sync the inode we authenticated, not a temporary loser.
            barrier.sync_witness_file()?;
        }
        if !self.terminal_loose_flush {
            barrier.check_private_directory(shard)?;
            return shard.sync();
        }
        if mutated {
            barrier.mutated();
        }
        barrier.sync_private_directory(shard)?;
        if !mutated {
            barrier.sync_private_ancestors(root)?;
        }
        barrier.finish()?.acknowledge();
        Ok(())
    }

    /// Stores content verified where it came in, without hashing it again. Content
    /// over the chunking threshold is stored as chunks.
    pub fn put_verified(&self, content: VerifiedContent<&[u8]>) -> Result<(), ContentStoreError> {
        if let Some(destination) = self.overlay_destination() {
            return destination.put_verified(content);
        }
        if is_chunked(content.len()) {
            return self.put_chunked(content);
        }
        self.put_whole(content)
    }

    /// Stores `content`, over the chunking threshold, as chunks and a manifest. Its
    /// ID is known, so only the chunks are hashed.
    fn put_chunked(&self, content: VerifiedContent<&[u8]>) -> Result<(), ContentStoreError> {
        let id = content.id();
        if !self.must_replay_loose_dependencies() && self.can_reuse_for_write(id)? {
            return Ok(());
        }
        let root = self
            .must_replay_loose_dependencies()
            .then(|| self.open_write_root())
            .transpose()?;
        let store = |piece: VerifiedContent<&[u8]>| match &root {
            Some(root) => self.put_whole_in(root, piece),
            None => {
                if !self.can_reuse_for_write(piece.id())? {
                    self.put_whole(piece)?;
                }
                Ok(())
            }
        };
        // Repeated chunks can share one durability proof within this call.
        // The set is bounded by the existing manifest's input cardinality.
        let seen = std::cell::RefCell::new(HashSet::new());
        let unique = |piece: VerifiedContent<&[u8]>| {
            if seen.borrow_mut().insert(piece.id()) {
                store(piece)?;
            }
            Ok(())
        };
        let envelope = crate::content_stream::chunked_envelope(content, unique, unique)?;
        self.put_chunk_manifest(id, envelope)
    }

    pub(crate) fn put_chunk_manifest(
        &self,
        id: ContentId,
        envelope: Vec<u8>,
    ) -> Result<(), ContentStoreError> {
        if let Some(destination) = self.overlay_destination() {
            return destination.put_chunk_manifest(id, envelope);
        }
        if !self.must_replay_loose_dependencies() {
            return self.put_raw_envelope(id, envelope);
        }
        let root = self.open_write_root()?;
        self.write_loose_checked(
            &root,
            id,
            |file| {
                let (actual_header, actual_payload) = read_envelope(file, id)?;
                // A freshly encoded canonical manifest commits to chunk order,
                // IDs, and every declared length. Compare the payload exactly.
                if actual_header.codec != codec::Codec::Chunked
                    || actual_payload != envelope[codec::ENVELOPE_HEADER_LEN..]
                {
                    return Err(ContentStoreError::DeltaResolution {
                        id,
                        reason: "visible chunk manifest differs from the verified input".into(),
                    });
                }
                Ok(())
            },
            || Ok(std::borrow::Cow::Borrowed(&envelope)),
        )
    }

    pub(crate) fn loose_dependency_root(
        &self,
    ) -> Result<Option<PrivateDirectory>, ContentStoreError> {
        let destination = self.write_destination();
        if !matches!(destination.target, WriteTarget::Loose) {
            return Ok(None);
        }
        match destination.open_read_root() {
            Ok(root) => Ok(Some(root)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn write_durability(&self) -> Durability {
        self.write_destination().durability
    }

    pub(crate) fn write_destination(&self) -> &Self {
        self.overlay_destination().unwrap_or(self)
    }

    pub(crate) fn checked_stored(
        &self,
        id: ContentId,
        epoch: &CheckedContentEpoch,
    ) -> Result<StoredContent, ContentStoreError> {
        let destination = self.write_destination();
        if let Some(backend) = destination.write_backend()? {
            return backend.settled()?.get_checked_stored(id, epoch);
        }
        let root = destination
            .open_read_root()
            .map_err(|error| missing_io(id, error))?;
        destination.checked_local_stored(&root, id)
    }

    fn checked_local_stored(
        &self,
        root: &PrivateDirectory,
        id: ContentId,
    ) -> Result<StoredContent, ContentStoreError> {
        let mut evidence = crate::content_presence::LooseDependencyBatch::new(root);
        let stored = evidence.read(id)?;
        evidence.flush()?;
        Ok(stored)
    }

    pub(crate) fn checked_stored_for_write(
        &self,
        id: ContentId,
        epoch: &CheckedContentEpoch,
    ) -> Result<StoredContent, ContentStoreError> {
        let destination = self.write_destination();
        if let Some(backend) = destination.write_backend()? {
            return backend.get_checked_stored_for_write(id, epoch);
        }
        let root = destination
            .open_read_root()
            .map_err(|error| missing_io(id, error))?;
        destination.checked_local_stored_for_write(&root, id)
    }

    fn checked_local_stored_for_write(
        &self,
        root: &PrivateDirectory,
        id: ContentId,
    ) -> Result<StoredContent, ContentStoreError> {
        let mut evidence =
            crate::content_presence::LooseDependencyBatch::for_write(root, self.write_durability());
        let stored = evidence.read(id)?;
        evidence.flush()?;
        Ok(stored)
    }

    /// Internal reuse in the same write transaction is distinct from an
    /// affirmative publication proof. A deferred packed backend checks for
    /// an owned reusable locator without certifying its physical durability.
    pub(crate) fn can_reuse_for_write(&self, id: ContentId) -> Result<bool, ContentStoreError> {
        let destination = self.write_destination();
        if destination.write_durability() == Durability::Durable {
            return destination.prove_present(id).map(|proof| proof.is_some());
        }
        if let Some(backend) = destination.write_backend()? {
            return backend.can_reuse_unpublished(id);
        }
        let Some(root) = destination.loose_dependency_root()? else {
            return Ok(false);
        };
        let mut checked =
            crate::content_presence::LooseDependencyBatch::for_write(&root, Durability::Deferred);
        let stored = match checked.read(id) {
            Ok(stored) => stored,
            Err(ContentStoreError::Missing(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        Self::verify_with_loose_evidence(id, stored, &mut checked)?;
        Ok(true)
    }

    pub(crate) fn get_bounded_for_publication(
        &self,
        id: ContentId,
        max: usize,
        epoch: &CheckedContentEpoch,
    ) -> Result<Vec<u8>, ContentStoreError> {
        resolve_delta_chain(id, max, |id| self.checked_stored(id, epoch))
            .map(VerifiedContent::into_inner)
    }

    pub(crate) fn get_bounded_for_write(
        &self,
        id: ContentId,
        max: usize,
        epoch: &CheckedContentEpoch,
    ) -> Result<Vec<u8>, ContentStoreError> {
        resolve_delta_chain(id, max, |id| self.checked_stored_for_write(id, epoch))
            .map(VerifiedContent::into_inner)
    }

    /// Every one of `ids` is present where this store writes, without reading any of
    /// them. A packed store answers from what it has settled. A standalone loose store
    /// has no record of that, so there a name is all this checks: it admits nothing, and
    /// [`Self::require_publication_closure`] reads and settles them before a head may
    /// name them.
    pub(crate) fn require_checked_presence(
        &self,
        ids: &[ContentId],
        epoch: &CheckedContentEpoch,
    ) -> Result<(), ContentStoreError> {
        if ids.is_empty() {
            return Ok(());
        }
        let Some(backend) = self.write_backend()? else {
            return self.write_destination().require_observed(ids);
        };
        let backend = backend.settled()?;
        let mut proven = HashSet::with_capacity(ids.len());
        for block in ids.chunks(PRESENCE_BATCH_KEYS) {
            backend.prove_present_block(block, &mut proven, epoch)?;
        }
        match ids.iter().find(|id| !proven.contains(id)) {
            Some(&missing) => Err(ContentStoreError::Missing(missing)),
            None => Ok(()),
        }
    }

    /// Every one of `ids` is visible through this view. An observation, never evidence
    /// for a publication.
    pub(crate) fn require_observed(&self, ids: &[ContentId]) -> Result<(), ContentStoreError> {
        let present = self.observe().existing_ids(ids)?;
        match ids.iter().find(|id| !present.contains(id)) {
            Some(&missing) => Err(ContentStoreError::Missing(missing)),
            None => Ok(()),
        }
    }

    pub(crate) fn must_replay_loose_dependencies(&self) -> bool {
        let destination = self.write_destination();
        matches!(destination.target, WriteTarget::Loose)
            && destination.terminal_loose_flush
            && destination.durability == Durability::Durable
    }

    /// Stores `content` as one envelope, whatever its length.
    pub(crate) fn put_whole(
        &self,
        content: VerifiedContent<&[u8]>,
    ) -> Result<(), ContentStoreError> {
        if let Some(destination) = self.overlay_destination() {
            return destination.put_whole(content);
        }
        if let Some(backend) = self.write_backend()? {
            return backend.put_many(&[content]);
        }
        let root = self.open_write_root()?;
        self.put_whole_in(&root, content)
    }

    fn put_whole_in(
        &self,
        root: &PrivateDirectory,
        content: VerifiedContent<&[u8]>,
    ) -> Result<(), ContentStoreError> {
        let (id, bytes) = (content.id(), content.into_inner());
        self.write_loose(root, id, Some(bytes), || {
            codec::encode_envelope(bytes)
                .map(std::borrow::Cow::Owned)
                .map_err(|error| codec_error(id, usize::MAX, error))
        })
    }

    #[tracing::instrument(name = "content_get", level = "debug", skip_all)]
    pub fn get(&self, id: ContentId) -> Result<Vec<u8>, ContentStoreError> {
        self.get_bounded(id, usize::MAX)
    }

    /// Reads content as [`Self::get`] does, keeping the identity the read proved.
    #[tracing::instrument(name = "content_get", level = "debug", skip_all)]
    pub fn get_verified(&self, id: ContentId) -> Result<VerifiedContent, ContentStoreError> {
        resolve_delta_chain(id, usize::MAX, |current_id| self.stored(current_id))
    }

    /// Reads and verifies content while refusing to allocate more than `max` bytes for it.
    ///
    /// Transparently resolves delta chains: if the envelope uses a delta codec,
    /// follows the base reference chain (up to 16 links)
    /// and reconstructs the content by applying patches in reverse. The `max`
    /// bound applies to the final reconstructed output, not to intermediate
    /// base fetches.
    pub fn get_bounded(&self, id: ContentId, max: usize) -> Result<Vec<u8>, ContentStoreError> {
        resolve_delta_chain(id, max, |current_id| self.stored(current_id))
            .map(VerifiedContent::into_inner)
    }

    /// Read a local envelope file and return (header, raw stored payload).
    pub(crate) fn read_local_raw_envelope(
        &self,
        id: ContentId,
    ) -> Result<(codec::EnvelopeHeader, Vec<u8>), ContentStoreError> {
        read_envelope(&self.open_local_envelope(id)?, id)
    }

    pub(crate) fn open_local_envelope(&self, id: ContentId) -> Result<fs::File, ContentStoreError> {
        let mut hex = [0; 64];
        let (prefix, leaf) = loose_name(id, &mut hex);
        let read = || self.open_read_root()?.open_child(prefix)?.read_file(leaf);
        match read() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(ContentStoreError::Missing(id))
            }
            result => Ok(result?),
        }
    }

    /// The byte length of `id`'s content, from stored metadata alone. No payload is read
    /// and no delta chain is resolved, so sizing work stays cheap. The length is not
    /// checked against the content itself; reading the bytes does that.
    pub fn logical_length(&self, id: ContentId) -> Result<u64, ContentStoreError> {
        if let Some(backend) = &self.backend {
            return backend.logical_length(id);
        }
        self.read_local_logical_length(id)
    }

    /// The logical length recorded in a local envelope file's header.
    pub(crate) fn read_local_logical_length(
        &self,
        id: ContentId,
    ) -> Result<u64, ContentStoreError> {
        let mut file = self.open_local_envelope(id)?;
        Ok(read_loose_header(id, &mut file)?.logical_length)
    }

    /// Whether `id` is stored, from stored metadata alone: like
    /// [`Self::logical_length`], it reads no payload and does not check the content.
    #[must_use]
    pub fn observed_contains(&self, id: ContentId) -> bool {
        if let Some(backend) = &self.backend {
            return backend.logical_length(id).is_ok();
        }
        self.open_read_root()
            .is_ok_and(|root| Self::contains_in(&root, id))
    }

    fn contains_in(root: &PrivateDirectory, id: ContentId) -> bool {
        let mut hex = [0; 64];
        let (prefix, leaf) = loose_name(id, &mut hex);
        root.open_child(prefix)
            .and_then(|shard| shard.regular_file_len(leaf))
            .is_ok_and(|len| len.is_some())
    }

    /// Which of `candidates` are stored. A blob store answers with concurrent
    /// header reads, or from a listing when that takes fewer requests; a local store
    /// checks each.
    pub fn existing_ids(
        &self,
        candidates: &[ContentId],
    ) -> Result<HashSet<ContentId>, ContentStoreError> {
        if let Some(backend) = &self.backend {
            if let Some(found) = backend.existing_ids(candidates) {
                return found;
            }
            return Ok(candidates
                .iter()
                .copied()
                .filter(|id| self.observed_contains(*id))
                .collect());
        }
        let Ok(root) = self.open_read_root() else {
            return Ok(HashSet::new());
        };
        Ok(candidates
            .iter()
            .copied()
            .filter(|id| Self::contains_in(&root, *id))
            .collect())
    }

    /// What each of `ids`'s stored records refers to, in order (see
    /// [`crate::record_info`]). A blob store reads a record's header and a delta's
    /// base reference in one ranged read, and a chunked blob's manifest whole;
    /// a backend that checks content as it reads it (a packed store) keeps its own
    /// records whole, so they refer to nothing.
    pub fn record_references(
        &self,
        ids: &[ContentId],
    ) -> Result<Vec<crate::RecordReferences>, ContentStoreError> {
        if let Some(backend) = &self.backend
            && let Some(found) = backend.references_many(ids)
        {
            return found;
        }
        ids.iter()
            .map(|&id| match self.stored(id)? {
                StoredContent::Verified(_) => Ok(crate::RecordReferences::None),
                StoredContent::Envelope(header, payload) => {
                    crate::content_blobs::payload_references(id, &header, &payload)
                }
            })
            .collect()
    }

    /// Loose fallback path, not a locator for packed content.
    #[must_use]
    pub fn path(&self, id: ContentId) -> PathBuf {
        let encoded = id.to_string();
        self.root.join(&encoded[..2]).join(&encoded[2..])
    }

    fn verify_loose_incumbent(
        &self,
        root: &PrivateDirectory,
        id: ContentId,
        expected: Option<&[u8]>,
        file: &fs::File,
    ) -> Result<(), ContentStoreError> {
        let (header, payload) = read_envelope(file, id)?;
        if header.codec == codec::Codec::Chunked {
            let manifest = crate::content_stream::chunk_manifest(id, header, payload)?;
            let mut evidence = crate::content_presence::LooseDependencyBatch::for_write(
                root,
                self.write_durability(),
            );
            return Self::check_loose_manifest(id, &manifest, &mut evidence);
        }
        let initial = std::cell::Cell::new(Some(StoredContent::Envelope(header, payload)));
        let actual = resolve_delta_chain(id, usize::MAX, |current| {
            if current == id
                && let Some(record) = initial.take()
            {
                return Ok(record);
            }
            self.checked_local_stored_for_write(root, current)
        })?;
        if expected.is_some_and(|bytes| bytes != actual.bytes()) {
            return Err(ContentStoreError::InvalidFormat {
                id,
                reason: "incumbent bytes differ from the verified write".into(),
            });
        }
        Ok(())
    }

    fn verify_existing(
        &self,
        id: ContentId,
        expected_bytes: &[u8],
        file: &fs::File,
    ) -> Result<(), ContentStoreError> {
        let (header, payload) = read_envelope(file, id)?;
        let initial = std::cell::RefCell::new(Some(StoredContent::Envelope(header, payload)));
        let actual_bytes = resolve_delta_chain(id, usize::MAX, |current| {
            if current == id
                && let Some(record) = initial.borrow_mut().take()
            {
                return Ok(record);
            }
            self.stored(current)
        })?
        .into_inner();
        if actual_bytes != expected_bytes {
            return Err(ContentStoreError::Corrupt {
                expected: id,
                actual: ContentId::of(&actual_bytes),
            });
        }
        Ok(())
    }
}

pub(crate) fn loose_name(id: ContentId, hex: &mut [u8; 64]) -> (&OsStr, &OsStr) {
    hex::encode_to_slice(id.as_bytes(), &mut hex[..]).expect("digest has fixed size");
    let hex = std::str::from_utf8(hex).expect("hex is ASCII");
    (OsStr::new(&hex[..2]), OsStr::new(&hex[2..]))
}

pub(crate) fn read_loose_header(
    id: ContentId,
    file: &mut fs::File,
) -> Result<codec::EnvelopeHeader, ContentStoreError> {
    let physical_length = file.metadata()?.len();
    codec::read_envelope_file_header(file, physical_length)
        .map_err(|error| envelope_file_error(id, error))
}

pub(crate) fn read_envelope(
    mut file: &fs::File,
    id: ContentId,
) -> Result<(codec::EnvelopeHeader, Vec<u8>), ContentStoreError> {
    let physical_length = file.metadata()?.len();
    codec::read_envelope_file_raw(&mut file, physical_length)
        .map_err(|error| envelope_file_error(id, error))
}

/// Whether content `length` bytes long is stored as chunks.
pub(crate) fn is_chunked(length: usize) -> bool {
    is_chunked_length(length as u64)
}

pub(crate) fn is_chunked_length(length: u64) -> bool {
    length > wheat_core::CHUNKED_CONTENT_THRESHOLD
}

#[cfg(test)]
fn read_exact_content(
    reader: &mut impl io::Read,
    id: ContentId,
    size: usize,
) -> Result<Vec<u8>, ContentStoreError> {
    let mut bytes = vec![0; size];
    if let Err(error) = reader.read_exact(&mut bytes) {
        return if error.kind() == io::ErrorKind::UnexpectedEof {
            Err(ContentStoreError::Changed { id })
        } else {
            Err(ContentStoreError::Io(error))
        };
    }
    let mut extra = [0_u8; 1];
    if reader.read(&mut extra)? != 0 {
        return Err(ContentStoreError::Changed { id });
    }
    Ok(bytes)
}

fn nonempty_parent(path: &Path) -> Option<&Path> {
    if path == Path::new(".") {
        None
    } else {
        path.parent().map(nonempty_path)
    }
}

pub(crate) fn missing_io(id: ContentId, error: io::Error) -> ContentStoreError {
    if error.kind() == io::ErrorKind::NotFound {
        ContentStoreError::Missing(id)
    } else {
        error.into()
    }
}

pub(crate) fn deferred_backend_authority_error() -> ContentStoreError {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "deferred content backend cannot authorize publication",
    )
    .into()
}

fn nonempty_path(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod loose_dependency_tests;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod loose_raw_retry_tests;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn loose_manifest_retry_revalidates_and_settles_a_visible_dependency() {
        use crate::publication_fault::capture;

        let dir = tempfile::tempdir().unwrap();
        let store = ContentStore::new(dir.path().join("content"));
        let bytes = vec![0x81; wheat_core::CHUNKED_CONTENT_THRESHOLD as usize + 1];
        let content = VerifiedContent::new(bytes.as_slice());
        store.put_verified(content).unwrap();
        let (retry, sites) = capture(None, || store.put_verified(content));
        retry.unwrap();
        let terminal = sites
            .iter()
            .filter(|site| **site == "durability.device-flush")
            .count();
        assert!(
            terminal >= 2,
            "chunk and manifest need durable settlement: {sites:?}"
        );
        let (retry, sites) = capture(None, || {
            let mut writer = store.writer();
            writer.write_all(&bytes)?;
            writer.finish(Some(content.id())).map_err(io::Error::other)
        });
        assert_eq!(retry.unwrap(), content.id());
        assert!(
            sites
                .iter()
                .filter(|site| **site == "durability.device-flush")
                .count()
                >= 2,
            "{sites:?}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn loose_content_install_and_adoption_require_a_terminal_device_flush() {
        use crate::publication_fault::capture;

        let run = |cut| {
            let temp = tempfile::tempdir().unwrap();
            let store =
                ContentStore::with_durability(temp.path().join("content"), Durability::Durable);
            let content = VerifiedContent::new(b"durable loose content".as_slice());
            let write = || store.put_whole(content);
            let (result, sites) = capture(cut, write);
            assert_eq!(store.get(content.id()).unwrap(), content.bytes());
            let (retried, retry_sites) = capture(None, write);
            retried.unwrap();
            assert_eq!(retry_sites.last(), Some(&"durability.device-flush"));
            let (failed_retry, _) = capture(Some(retry_sites.len() - 1), write);
            assert!(failed_retry.is_err());
            (result, sites)
        };
        let (result, sites) = run(None);
        result.unwrap();
        assert_eq!(sites.last(), Some(&"durability.device-flush"));
        let (result, reached) = run(Some(sites.len() - 1));
        assert!(result.is_err());
        assert_eq!(reached, sites);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn loose_content_writers_refuse_an_invalid_shard_directory() {
        use std::os::unix::fs::symlink;

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("content");
        let outside = fixture.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        let store = ContentStore::with_durability(root, Durability::Deferred);
        let content = VerifiedContent::new(b"loose content".as_slice());
        let id = content.id();
        symlink(&outside, store.path(id).parent().unwrap()).unwrap();
        let whole = store.put_whole(content);
        let envelope =
            store.write_local_envelope(id, &codec::encode_envelope(b"loose content").unwrap());
        assert!(
            whole.is_err() && envelope.is_err(),
            "whole: {whole:?}; envelope: {envelope:?}"
        );
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn held_loose_content_uses_original_parent_after_path_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store");
        let displaced = temp.path().join("displaced");
        let parent = Arc::new(PrivateDirectory::open(&path, true).unwrap());
        let content_root = path.join("loose-content");
        let store = ContentStore::with_held_parent(
            content_root.clone(),
            parent,
            OsStr::new("loose-content"),
            Durability::Deferred,
        );
        fs::rename(&path, &displaced).unwrap();
        let replacement = ContentStore::with_durability(content_root, Durability::Deferred);
        let id = replacement.put(b"replacement").unwrap();
        assert!(!store.observed_contains(id));
        assert!(matches!(store.get(id), Err(ContentStoreError::Missing(missing)) if missing == id));
        let original = store.put(b"original").unwrap();
        assert_eq!(store.get(original).unwrap(), b"original");
        assert_eq!(store.logical_length(original).unwrap(), 8);
        assert_eq!(
            store.existing_ids(&[id, original]).unwrap(),
            HashSet::from([original])
        );
        assert!(!replacement.observed_contains(original));
        assert_eq!(
            ContentStore::new(displaced.join("loose-content"))
                .get(original)
                .unwrap(),
            b"original"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn losing_exclusive_content_install_authenticates_and_rebarriers_winner() {
        use crate::publication_fault::capture;
        let run = |winner: &[u8], cut| {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("content");
            let store = ContentStore::new(&root);
            let held = PrivateDirectory::open(&root, true).unwrap();
            let expected = b"content winner";
            let id = VerifiedContent::new(expected.as_slice()).id();
            let installed = store.path(id);
            let (result, sites) = capture(cut, || {
                store.write_loose(&held, id, Some(expected), || {
                    // The initial held read has already missed. Publish the
                    // competing inode before the losing exclusive rename.
                    fs::write(&installed, codec::encode_envelope(winner).unwrap())?;
                    Ok(codec::encode_envelope(expected).unwrap().into())
                })
            });
            assert_eq!(
                fs::read_dir(installed.parent().unwrap()).unwrap().count(),
                1
            );
            assert_eq!(
                fs::read(&installed).unwrap(),
                codec::encode_envelope(winner).unwrap()
            );
            (result, sites)
        };
        let expected = b"content winner";
        let (result, sites) = run(expected, None);
        result.unwrap();
        assert_eq!(sites.last(), Some(&"durability.device-flush"));
        assert!(sites.contains(&"directory.leaf-unlink"));
        assert!(run(expected, Some(sites.len() - 1)).0.is_err());
        let (wrong, sites) = run(b"wrong inode contents", None);
        assert!(wrong.is_err());
        assert!(!sites.contains(&"durability.device-flush"));
    }

    fn raw_envelope(bytes: &[u8]) -> (codec::EnvelopeHeader, Vec<u8>) {
        (
            codec::EnvelopeHeader {
                codec: codec::Codec::Raw,
                stored_length: bytes.len() as u64,
                logical_length: bytes.len() as u64,
            },
            bytes.to_vec(),
        )
    }

    fn delta_envelope(
        base_id: ContentId,
        target_length: usize,
        patch: Vec<u8>,
    ) -> (codec::EnvelopeHeader, Vec<u8>) {
        let mut stored = Vec::with_capacity(crate::delta::BASE_REFERENCE_SIZE + patch.len());
        stored.extend_from_slice(base_id.as_bytes());
        stored.extend_from_slice(&patch);
        (
            codec::EnvelopeHeader {
                codec: codec::Codec::Delta,
                stored_length: stored.len() as u64,
                logical_length: target_length as u64,
            },
            stored,
        )
    }

    fn resolve_from(
        envelopes: HashMap<ContentId, (codec::EnvelopeHeader, Vec<u8>)>,
        id: ContentId,
        max: usize,
    ) -> Result<Vec<u8>, ContentStoreError> {
        resolve_delta_chain(id, max, |current_id| {
            envelopes
                .get(&current_id)
                .cloned()
                .map(StoredContent::from)
                .ok_or(ContentStoreError::Missing(current_id))
        })
        .map(VerifiedContent::into_inner)
    }

    #[test]
    fn exact_content_reader_detects_shrink_and_growth() {
        let id = ContentId::of(b"expected");
        assert!(matches!(
            read_exact_content(&mut &b"short"[..], id, 8),
            Err(ContentStoreError::Changed { id: actual }) if actual == id
        ));
        assert!(matches!(
            read_exact_content(&mut &b"too long"[..], id, 3),
            Err(ContentStoreError::Changed { id: actual }) if actual == id
        ));
        assert_eq!(
            read_exact_content(&mut &b"exact"[..], id, 5).unwrap(),
            b"exact"
        );
    }

    #[test]
    fn delta_resolution_allows_large_base_for_small_bounded_target() {
        let base = b"large base that is larger than the requested target";
        let target = b"small";
        let base_id = ContentId::of(base);
        let target_id = ContentId::of(target);
        let patch = crate::delta::compute_delta(base, target).unwrap_or_else(|| {
            // Git delta: base length, target length, then a five-byte literal.
            vec![
                base.len() as u8,
                target.len() as u8,
                target.len() as u8,
                b's',
                b'm',
                b'a',
                b'l',
                b'l',
            ]
        });
        let envelopes = HashMap::from([
            (base_id, raw_envelope(base)),
            (target_id, delta_envelope(base_id, target.len(), patch)),
        ]);

        assert_eq!(
            resolve_from(envelopes, target_id, target.len()).unwrap(),
            target
        );
    }

    #[test]
    fn delta_resolution_enforces_request_boundary_before_patch_allocation() {
        let base = b"base";
        let target = b"base!";
        let base_id = ContentId::of(base);
        let target_id = ContentId::of(target);
        // The patch body is immaterial: the envelope target is rejected first.
        let envelopes = HashMap::from([
            (base_id, raw_envelope(base)),
            (target_id, delta_envelope(base_id, target.len(), vec![4, 5])),
        ]);

        assert!(matches!(
            resolve_from(envelopes, target_id, target.len() - 1),
            Err(ContentStoreError::TooLarge { id, max: 4, minimum: 5 }) if id == target_id
        ));
    }

    #[test]
    fn delta_resolution_rejects_patch_and_envelope_target_mismatch() {
        let base = b"base";
        let target_id = ContentId::of(b"base!");
        let base_id = ContentId::of(base);
        // Patch declares four output bytes while the envelope authenticates five.
        let envelopes = HashMap::from([
            (base_id, raw_envelope(base)),
            (target_id, delta_envelope(base_id, 5, vec![4, 4, 0x90, 4])),
        ]);

        assert!(matches!(
            resolve_from(envelopes, target_id, 5),
            Err(ContentStoreError::DeltaResolution { .. })
        ));
    }

    #[test]
    fn delta_resolution_enforces_hard_limit_even_with_unbounded_request() {
        let base_id = ContentId::of(b"base");
        let target_id = ContentId::of(b"target");
        let mut envelope = delta_envelope(base_id, 0, vec![4, 0]);
        envelope.0.logical_length = codec::HARD_LOGICAL_RECORD_BYTES as u64 + 1;
        let envelopes = HashMap::from([(target_id, envelope)]);

        assert!(matches!(
            resolve_from(envelopes, target_id, usize::MAX),
            Err(ContentStoreError::TooLarge { id, minimum, .. })
                if id == target_id && minimum == codec::HARD_LOGICAL_RECORD_BYTES + 1
        ));
    }

    #[test]
    fn delta_resolution_rejects_wrong_base_even_when_patch_replaces_every_byte() {
        let base_id = ContentId::of(b"good");
        let target = b"small";
        let target_id = ContentId::of(target);
        let patch = vec![4, 5, 5, b's', b'm', b'a', b'l', b'l'];
        let envelopes = HashMap::from([
            (base_id, raw_envelope(b"evil")),
            (target_id, delta_envelope(base_id, target.len(), patch)),
        ]);
        assert!(matches!(
            resolve_from(envelopes, target_id, target.len()),
            Err(ContentStoreError::Corrupt { expected, .. }) if expected == base_id
        ));
    }

    #[test]
    fn delta_resolution_rejects_wrong_intermediate_even_when_final_patch_ignores_it() {
        let base_id = ContentId::of(b"base");
        let middle_id = ContentId::of(b"good");
        let target = b"small";
        let target_id = ContentId::of(target);
        let envelopes = HashMap::from([
            (base_id, raw_envelope(b"base")),
            (
                middle_id,
                delta_envelope(base_id, 4, vec![4, 4, 4, b'e', b'v', b'i', b'l']),
            ),
            (
                target_id,
                delta_envelope(middle_id, 5, vec![4, 5, 5, b's', b'm', b'a', b'l', b'l']),
            ),
        ]);
        assert!(matches!(
            resolve_from(envelopes, target_id, target.len()),
            Err(ContentStoreError::Corrupt { expected, .. }) if expected == middle_id
        ));
    }

    #[test]
    fn delta_resolution_verifies_each_link_and_resolves_valid_chain() {
        let base = b"the quick brown fox jumps over the lazy dog".repeat(4);
        let middle = [base.as_slice(), b" middle"].concat();
        let target = [middle.as_slice(), b" target"].concat();
        let base_id = ContentId::of(&base);
        let middle_id = ContentId::of(&middle);
        let target_id = ContentId::of(&target);
        let middle_patch = crate::delta::compute_delta(&base, &middle).unwrap();
        let target_patch = crate::delta::compute_delta(&middle, &target).unwrap();
        let envelopes = HashMap::from([
            (base_id, raw_envelope(&base)),
            (
                middle_id,
                delta_envelope(base_id, middle.len(), middle_patch),
            ),
            (
                target_id,
                delta_envelope(middle_id, target.len(), target_patch),
            ),
        ]);

        assert_eq!(
            resolve_from(envelopes, target_id, target.len()).unwrap(),
            target
        );
    }
}
