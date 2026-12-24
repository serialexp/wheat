//! Public object/content adapters backed by immutable packed segments.
#[cfg(test)]
use std::fs;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    fmt,
    fs::File,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use thiserror::Error;
use wheat_core::{
    ContentGenerationCheck, ContentId, FileStamp, ObjectId, PhysicalContentGeneration,
    RepositoryEnvelopeId, VerifiedContent,
};

use super::{
    catalog::{
        CatalogError, Creation, ExclusiveCatalog, ListedRecord, LooseKind, LooseMetadataRecord,
        MetadataRepackInput, PackedCatalog, SharedCatalog,
    },
    generation_reader::GenerationReader,
    loose_files::{LooseDirectories, if_present},
    segment::{CONTENT_NAMESPACE, CheckedRecord, METADATA_NAMESPACE, VerifiedPayload},
    settlement::SettledRoot,
    trace::{PackedStoreTrace, PackedStoreTraceCounters},
};
use crate::content_store::{
    CheckedContentEpoch, ContentReadBackend, ContentWriteBackend, SettledContentBackend,
    StoredContent,
};
use crate::{
    ContentGenerationIndex, ContentGenerationManifest, ContentItem, ContentRepackLimits,
    ContentRepackPlan, ContentStore, ContentStoreError, Durability, ImmutableObjectStore,
    LocalPublicationStore, LooseObjectStore, ObjectKind, ObjectStoreError,
    PreparedContentGeneration, PublicationStore, RepositoryHead, RepositoryReader, RepositoryStore,
    RepositoryStoreError, StoredInventory, StoredObject, StoredRecord, StoredWrite,
    content_generation::{
        content_generation_index_leaf, content_generation_shard_manifest_leaf,
        content_generation_shard_pack_leaf, read_content_generation_index_in,
        read_content_generation_shards_in,
    },
    content_generation_index_path, content_generation_shard_manifest_path,
    content_generation_shard_pack_path,
    content_repack::{plan_content_repack, prepare_content_repack},
    directory_fs::PrivateDirectory,
    metadata_repack::{HistoryPlan, HistoryPlanLimits, MetadataDeltaPlan, plan_history_deltas},
};

const DEFAULT_LOOSE_THRESHOLD: usize = 128 * 1024;
const DEFAULT_REPACK_MAX_RECORDS: usize = 1_000_000;
const DEFAULT_REPACK_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct RepackOptions {
    /// Hard bound on authenticated packed records inventoried in one run.
    pub max_records: usize,
    /// Approximate uncompressed logical bytes per replacement segment.
    pub target_segment_bytes: u64,
    pub content_limits: ContentRepackLimits,
}

impl Default for RepackOptions {
    fn default() -> Self {
        Self {
            max_records: DEFAULT_REPACK_MAX_RECORDS,
            target_segment_bytes: DEFAULT_REPACK_SEGMENT_BYTES,
            content_limits: ContentRepackLimits::default(),
        }
    }
}

#[derive(Debug, Error)]
pub enum RepackError {
    #[error("repack options require non-zero limits")]
    InvalidOptions,
    #[error("repack is unsupported for deferred storage or pending maintenance")]
    Unsupported,
    #[error("repack inventory exceeds its {limit} record limit")]
    InventoryLimit { limit: usize },
    #[error("repack plan is stale; logical or physical authority changed")]
    StaleAuthority,
    #[error("repack repository authority failed: {0}")]
    Authority(String),
    #[error(transparent)]
    Content(#[from] ContentStoreError),
    #[error("repack authority is corrupt: {0}")]
    Corrupt(String),
    #[error("repack I/O failed: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug)]
pub struct RepackPlan {
    physical_authority: super::catalog::CatalogPhysicalAuthority,
    repository_head: RepositoryHead,
    options: RepackOptions,
    prepared_content: ContentRepackPlan,
    content_before: ContentGenerationStats,
    metadata_deltas: MetadataDeltaPlan,
    loose_metadata: Vec<LooseMetadataRecord>,
    pub estimated_replacement_structural_bytes: u64,
    pub estimated_replacement_content_bytes: u64,
    pub estimated_locator_manifest_bytes: u64,
    pub estimated_temporary_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepackReport {
    pub no_op: bool,
    pub physical_generation_before: u64,
    pub physical_generation_after: u64,
    pub segments_before: usize,
    pub segments_after: usize,
    pub physical_bytes_before: u64,
    pub physical_bytes_after: u64,
    pub repository_generation: u64,
    pub envelope_before: RepositoryEnvelopeId,
    pub envelope_after: RepositoryEnvelopeId,
    pub structural_record_count: u64,
    pub content_record_count: u64,
    pub full_content_before: u64,
    pub full_content_after: u64,
    pub delta_content_before: u64,
    pub delta_content_after: u64,
    pub max_delta_depth_before: u8,
    pub max_delta_depth_after: u8,
    /// Metadata records stored as in-segment deltas after the repack.
    pub metadata_delta_records: u64,
    pub max_metadata_delta_depth: u8,
    /// Loose metadata objects moved into segments (their files are removed).
    pub loose_metadata_absorbed: u64,
    pub estimated_temporary_bytes: u64,
    pub bytes_written: u64,
    pub bytes_retired: u64,
    pub validated: bool,
}

/// What a packed store's files take on disk, by kind.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StoredBytes {
    /// Sealed segments.
    pub segments: u64,
    /// The segment appends go to.
    pub active_segment: u64,
    /// The selected content generation's index and shards.
    pub content_generation: u64,
    /// Objects too large for a segment.
    pub loose_objects: u64,
    /// Content too large for a segment, and delta envelopes.
    pub loose_content: u64,
}

impl StoredBytes {
    /// All of it.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.segments
            .saturating_add(self.active_segment)
            .saturating_add(self.content_generation)
            .saturating_add(self.loose_objects)
            .saturating_add(self.loose_content)
    }
}

#[derive(Clone)]
pub struct PackedObjectStore {
    engine: Arc<PackedEngine>,
}

struct PackedEngine {
    catalog: SharedCatalog,
    generation_reader: Mutex<Option<GenerationReader>>,
    objects: LooseObjectStore,
    content: ContentStore,
    /// Where `objects` and `content` keep their files, which the catalog records.
    loose: LooseDirectories,
    /// The on-disk size of the selected content generation's files.
    generation_bytes: AtomicU64,
    content_root: PathBuf,
    loose_threshold: usize,
    durability: Durability,
    settled: Option<SettledRoot>,
    trace: Option<Arc<PackedStoreTraceCounters>>,
    /// What readers read until the next sweep; see [`sweep`].
    epoch: Mutex<Arc<sweep::Epoch>>,
}

#[path = "checked_content.rs"]
mod checked_content;
#[path = "structural_admission.rs"]
mod structural_admission;
#[path = "sweep.rs"]
mod sweep;
pub(crate) use sweep::RETIRED_DIRECTORY;

/// A packed store all of whose files are on media, or are synced before the catalog
/// names them. Every admission and qualification is a method of this view, so none
/// can run against a deferred store.
#[derive(Clone, Copy)]
struct SettledEngine<'a> {
    engine: &'a PackedEngine,
    _root: SettledRoot,
}

impl PackedEngine {
    fn settled(&self) -> Option<SettledEngine<'_>> {
        self.settled.map(|root| SettledEngine {
            engine: self,
            _root: root,
        })
    }
}

impl fmt::Debug for PackedObjectStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackedObjectStore")
            .field("loose_threshold", &self.engine.loose_threshold)
            .finish_non_exhaustive()
    }
}

/// Loose files a write added, with their lengths.
type AddedFiles = Vec<([u8; 32], u64)>;

impl PackedEngine {
    /// Runs `write`, which writes loose files of `kind` for `ids`, recorded in the
    /// catalog around it: pending before, settled by what is on disk after.
    /// After a failed write, reestablish namespace durability before settling, or
    /// leave the pending rows for recovery. Returns added files and their lengths.
    fn writing_loose<E>(
        &self,
        kind: LooseKind,
        ids: &[[u8; 32]],
        error: impl Fn(CatalogError) -> E,
        write: impl FnOnce() -> Result<(), E>,
    ) -> Result<AddedFiles, E> {
        let (mut admission, recorded) = self.intend_loose_writes(kind, ids).map_err(&error)?;
        self.finish_loose_write(&mut admission, kind, &recorded, write(), error)
    }

    fn intend_loose_writes(
        &self,
        kind: LooseKind,
        ids: &[[u8; 32]],
    ) -> Result<(super::catalog::LooseAdmission, Vec<[u8; 32]>), CatalogError> {
        let mut catalog = self.catalog.exclusive()?;
        let mut admission = catalog.admit_loose_batch()?;
        let recorded = catalog.intend_loose_writes(kind, ids, &mut admission)?;
        Ok((admission, recorded))
    }

    fn finish_loose_write<E>(
        &self,
        admission: &mut super::catalog::LooseAdmission,
        kind: LooseKind,
        recorded: &[[u8; 32]],
        result: Result<(), E>,
        error: impl Fn(CatalogError) -> E,
    ) -> Result<AddedFiles, E> {
        match result {
            Ok(()) => {
                let added = self.settle_loose(kind, recorded).map_err(error)?;
                admission.finish();
                Ok(added)
            }
            Err(error) => {
                // Only this writer's rows can be reconciled here. Retain the
                // original write error, but abandon admission if recovery failed.
                if !recorded.is_empty()
                    && self
                        .catalog
                        .exclusive()
                        .and_then(|mut catalog| {
                            self.loose.reconcile_kind(
                                &mut catalog,
                                kind,
                                recorded,
                                self.durability,
                                false,
                            )
                        })
                        .is_ok()
                {
                    admission.finish();
                }
                Err(error)
            }
        }
    }

    /// Settles `recorded` by what is on disk now, and returns the files that are
    /// there, with their lengths.
    fn settle_loose(
        &self,
        kind: LooseKind,
        recorded: &[[u8; 32]],
    ) -> Result<AddedFiles, CatalogError> {
        // A matching row can belong to a writer whose barrier failed. Even
        // when we own none of the rows, our successful adoption must flush.
        if recorded.is_empty() {
            if kind == LooseKind::Content {
                self.catalog.exclusive()?.flush_loose_content_batch()?;
            }
            return Ok(Vec::new());
        }
        let files = self.loose.lengths(kind, recorded)?;
        let mut catalog = self.catalog.exclusive()?;
        if kind == LooseKind::Content {
            catalog.flush_loose_content_batch()?;
        }
        catalog.settle_loose(kind, &files)?;
        Ok(files
            .into_iter()
            .filter_map(|(id, length)| Some((id, length?)))
            .collect())
    }

    /// Stores delta envelopes as loose content files, and returns the files added.
    fn put_loose_envelopes(
        &self,
        envelopes: &[(ContentId, Vec<u8>)],
    ) -> Result<AddedFiles, ContentStoreError> {
        let Some((first, _)) = envelopes.first() else {
            return Ok(Vec::new());
        };
        let first = *first;
        let ids = envelopes
            .iter()
            .map(|(id, _)| *id.as_bytes())
            .collect::<Vec<_>>();
        self.writing_loose(
            LooseKind::Content,
            &ids,
            |error| content_catalog_error(first, error),
            || {
                self.content
                    .put_raw_envelopes(envelopes, LOOSE_WRITE_CONCURRENCY)
            },
        )
    }

    /// `id`'s record from the published content generation, a segment or a loose
    /// envelope, in that order.
    fn read_stored(&self, id: ContentId) -> Result<StoredContent, ContentStoreError> {
        if let Some(record) = self.with_generation(id, |reader| reader.read(id))? {
            return Ok(record.into());
        }
        // Content not yet repacked lives in segments as raw bytes, which the segment's
        // reader verified as it read them.
        let value = self
            .catalog
            .get_bounded(CONTENT_NAMESPACE, *id.as_bytes(), usize::MAX)
            .map_err(|error| content_catalog_error(id, error))?;
        if let Some(content) = value.and_then(VerifiedPayload::into_content) {
            return Ok(StoredContent::Verified(content));
        }
        // Fall back to loose content store (which uses envelope files).
        self.content
            .read_local_raw_envelope(id)
            .map(StoredContent::from)
    }

    fn prove_catalog_content(
        &self,
        catalog: &mut PackedCatalog,
        id: ContentId,
    ) -> Result<bool, checked_content::ContentAdmissionError> {
        if self
            .with_admitted_generation(id, catalog.content_generation(), |reader| {
                reader.logical_length(id)
            })?
            .is_some()
            || catalog.contains_admitted_content(*id.as_bytes())?
        {
            return Ok(true);
        }
        Ok(catalog.settled_loose_content(id.as_bytes())?)
    }

    fn prove_content(&self, id: ContentId) -> Result<bool, ContentStoreError> {
        self.admit_content(id, |catalog| {
            catalog.prepare_write()?;
            self.prove_catalog_content(catalog, id)
        })
    }

    /// Stores the blobs of `contents` too large for a segment as loose files, and
    /// those over the chunking threshold as loose chunks and then their manifests.
    /// Returns the catalog records of the rest, for the caller to append, and the
    /// loose files added.
    fn content_records<'c>(
        &self,
        contents: impl ExactSizeIterator<Item = VerifiedContent<&'c [u8]>> + Clone,
    ) -> Result<(Vec<CheckedRecord<'c>>, AddedFiles), ContentStoreError> {
        if let Some(trace) = &self.trace {
            trace.content_put_batch(
                contents.len(),
                contents.clone().map(|content| content.len()).sum(),
            );
        }
        let mut records = Vec::new();
        let mut loose = Vec::new();
        let mut manifests = Vec::new();
        // A chunk or part repeated within a blob or across blobs is written once.
        let mut chunks = HashSet::new();
        let mut parts = Vec::new();
        for content in contents {
            if crate::content_store::is_chunked(content.len()) {
                if self.prove_content(content.id())? {
                    continue;
                }
                // Chunks and parts are loose whatever the threshold, so they are on
                // disk before the manifest that names them.
                let mut classify = |id| -> Result<bool, ContentStoreError> {
                    Ok(chunks.insert(id) && !self.prove_content(id)?)
                };
                let mut chunk_ids = Vec::new();
                let envelope = crate::content_stream::chunked_envelope(
                    content,
                    |chunk| {
                        chunk_ids.push(chunk);
                        Ok(())
                    },
                    |part| {
                        if classify(part.id())? {
                            parts.push(part.into_owned());
                        }
                        Ok(())
                    },
                )?;
                for chunk in chunk_ids {
                    if classify(chunk.id())? {
                        loose.push(chunk);
                    }
                }
                manifests.push((content.id(), envelope));
            } else if content.len() > self.loose_threshold {
                loose.push(content);
            } else {
                records.push(CheckedRecord::content(content));
            }
        }
        let mut added = Vec::new();
        loose.extend(parts.iter().map(VerifiedContent::borrowed));
        if let Some(first) = loose.first() {
            let first = first.id();
            let ids = loose
                .iter()
                .map(|content| *content.id().as_bytes())
                .collect::<Vec<_>>();
            added = self.writing_loose(
                LooseKind::Content,
                &ids,
                |error| content_catalog_error(first, error),
                || self.content.put_many(&loose, 1),
            )?;
        }
        added.extend(self.put_loose_envelopes(&manifests)?);
        Ok((records, added))
    }

    /// Runs `lookup` against the published content generation's reader, or returns
    /// `None` when no generation is published. The catalog lock is held throughout so a
    /// repack on this handle cannot retire the generation's pack mid-lookup.
    fn with_generation<T>(
        &self,
        id: ContentId,
        lookup: impl FnOnce(&mut GenerationReader) -> Result<Option<T>, ContentStoreError>,
    ) -> Result<Option<T>, ContentStoreError> {
        let catalog = self
            .catalog
            .published()
            .map_err(|error| content_catalog_error(id, error))?;
        self.with_selected_generation(id, catalog.content_generation(), lookup)
    }

    /// A leaf lock: taken under the catalog or alone, never the other way round.
    fn lock_generation(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, Option<GenerationReader>>, ContentStoreError> {
        self.generation_reader.lock().map_err(|_| {
            ContentStoreError::Io(io::Error::other("content generation reader mutex poisoned"))
        })
    }

    fn with_selected_generation<T>(
        &self,
        id: ContentId,
        generation: PhysicalContentGeneration,
        lookup: impl FnOnce(&mut GenerationReader) -> Result<Option<T>, ContentStoreError>,
    ) -> Result<Option<T>, ContentStoreError> {
        if generation.generation == 0 && generation.manifest == [0; 32] {
            return Ok(None);
        }
        let mut cached = self.lock_generation()?;
        if cached
            .as_ref()
            .is_none_or(|reader| !reader.matches(generation))
        {
            *cached = None;
            *cached = Some(
                GenerationReader::open(&self.loose.root, generation)
                    .map_err(|reason| ContentStoreError::InvalidFormat { id, reason })?,
            );
        }
        lookup(cached.as_mut().expect("generation reader initialized"))
    }
}

impl fmt::Debug for PackedEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackedEngine")
            .field("loose_threshold", &self.loose_threshold)
            .finish_non_exhaustive()
    }
}

impl PackedObjectStore {
    /// Rebuild a checked locator only for a new, held, unpublished copy.
    pub(crate) fn reconstruct_staged_locator<'a>(
        stage: &crate::repository_directory::OwnedCopyStorage<'_>,
        inventory: impl IntoIterator<Item = (&'a Path, u64, [u8; 32])>,
    ) -> Result<(), ObjectStoreError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return super::catalog::staged_locator::reconstruct(stage, inventory);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (stage, inventory);
            Err(io::Error::from(io::ErrorKind::Unsupported).into())
        }
    }

    /// Exclusively creates a new storage root under an existing parent.
    pub fn create(root: impl AsRef<Path>) -> Result<Self, ObjectStoreError> {
        Self::create_with_loose_threshold(root, DEFAULT_LOOSE_THRESHOLD)
    }

    /// Creates storage with constant-memory diagnostic counters enabled.
    pub fn create_traced(
        root: impl AsRef<Path>,
    ) -> Result<(Self, PackedStoreTrace), ObjectStoreError> {
        let store = Self::create_with_options(root.as_ref(), DEFAULT_LOOSE_THRESHOLD, true)?;
        Ok(store.with_trace())
    }

    /// Creates storage with a custom threshold for loose objects.
    pub fn create_with_loose_threshold(
        root: impl AsRef<Path>,
        loose_threshold: usize,
    ) -> Result<Self, ObjectStoreError> {
        Self::create_with_options(root.as_ref(), loose_threshold, false)
    }

    fn create_with_options(
        root: &Path,
        loose_threshold: usize,
        collect_trace: bool,
    ) -> Result<Self, ObjectStoreError> {
        let parent_path = root
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let parent = PrivateDirectory::open(parent_path, false)?;
        Self::create_in_with_options(&parent, root, loose_threshold, collect_trace)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn create_in(
        parent: &PrivateDirectory,
        root: &Path,
    ) -> Result<Self, ObjectStoreError> {
        Self::create_in_with_options(parent, root, DEFAULT_LOOSE_THRESHOLD, false)
    }

    fn create_in_with_options(
        parent: &PrivateDirectory,
        root: &Path,
        loose_threshold: usize,
        collect_trace: bool,
    ) -> Result<Self, ObjectStoreError> {
        use super::creation::{FreshStore, PACKED};
        let name = root
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let fresh = FreshStore::create(parent, name)?;
        let packed = fresh.create_packed()?;
        fresh.verify_links(&packed)?;
        let trace = collect_trace.then(|| Arc::new(PackedStoreTraceCounters::default()));
        let catalog = PackedCatalog::open_held(
            &root.join(PACKED),
            packed,
            Durability::Durable,
            trace.clone(),
            Creation::OwnedStorage(&fresh),
        )
        .map_err(object_catalog_error)?;
        Self::from_open_catalog(
            root,
            fresh.root,
            catalog,
            loose_threshold,
            Durability::Durable,
            trace,
        )
    }

    fn with_trace(self) -> (Self, PackedStoreTrace) {
        let trace = PackedStoreTrace {
            counters: Arc::downgrade(self.engine.trace.as_ref().expect("trace was enabled")),
        };
        (self, trace)
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self, ObjectStoreError> {
        Self::open_with_options(root, DEFAULT_LOOSE_THRESHOLD, Durability::Durable, false)
    }

    /// Opens storage for an isolated transaction whose entire directory remains
    /// invisible until [`crate::sync_staged_directory`] and atomic installation.
    pub fn open_deferred(root: impl AsRef<Path>) -> Result<Self, ObjectStoreError> {
        Self::open_with_options(root, DEFAULT_LOOSE_THRESHOLD, Durability::Deferred, false)
    }

    /// Opens deferred storage with constant-memory diagnostic counters enabled.
    pub fn open_deferred_traced(
        root: impl AsRef<Path>,
    ) -> Result<(Self, PackedStoreTrace), ObjectStoreError> {
        let store =
            Self::open_with_options(root, DEFAULT_LOOSE_THRESHOLD, Durability::Deferred, true)?;
        Ok(store.with_trace())
    }

    /// Opens durable storage with constant-memory diagnostic counters enabled.
    pub fn open_traced(
        root: impl AsRef<Path>,
    ) -> Result<(Self, PackedStoreTrace), ObjectStoreError> {
        let store =
            Self::open_with_options(root, DEFAULT_LOOSE_THRESHOLD, Durability::Durable, true)?;
        Ok(store.with_trace())
    }

    pub fn open_with_loose_threshold(
        root: impl AsRef<Path>,
        loose_threshold: usize,
    ) -> Result<Self, ObjectStoreError> {
        Self::open_with_options(root, loose_threshold, Durability::Durable, false)
    }

    fn open_with_options(
        root: impl AsRef<Path>,
        loose_threshold: usize,
        durability: Durability,
        collect_trace: bool,
    ) -> Result<Self, ObjectStoreError> {
        let root = root.as_ref();
        let trace = collect_trace.then(|| Arc::new(PackedStoreTraceCounters::default()));
        use super::creation::PACKED;
        let strict = cfg!(target_os = "macos") && durability == Durability::Durable;
        let (held_root, held_packed) = if strict {
            let held = PrivateDirectory::open(root, false)?;
            let packed = held.open_child(OsStr::new(PACKED))?;
            (held, packed)
        } else {
            let held = PrivateDirectory::provision_without_sync(root)?;
            let packed = held.ensure_child(OsStr::new(PACKED))?.0;
            (held, packed)
        };
        let catalog = PackedCatalog::open_held(
            &root.join(PACKED),
            held_packed,
            durability,
            trace.clone(),
            Creation::Existing(&held_root),
        )
        .map_err(object_catalog_error)?;
        Self::from_open_catalog(root, held_root, catalog, loose_threshold, durability, trace)
    }

    fn from_open_catalog(
        root: &Path,
        held_root: PrivateDirectory,
        mut catalog: PackedCatalog,
        loose_threshold: usize,
        durability: Durability,
        trace: Option<Arc<PackedStoreTraceCounters>>,
    ) -> Result<Self, ObjectStoreError> {
        let loose = LooseDirectories::from_held_root(root, held_root);
        loose
            .reconcile(&mut catalog, durability)
            .map_err(object_catalog_error)?;
        let content_generation = catalog.content_generation();
        let settled = catalog.settled();
        // The catalog's process lock remains held by `catalog`. Cleanup follows
        // recovery and validation, but never mutates catalog authority.
        check_content_generation(&mut catalog, &loose, &loose.root, content_generation)
            .and_then(|()| {
                remove_partial_generations(
                    &loose.root,
                    selected_number(content_generation),
                    &mut catalog,
                    |catalog| {
                        catalog
                            .ensure_recovery_authority()
                            .map_err(repack_catalog_error)
                    },
                    |catalog| catalog.flush_loose_namespace(),
                )
            })
            .map_err(|error| ObjectStoreError::Integrity(error.to_string()))?;
        let generation_bytes = generation_bytes(&loose.root, content_generation)?;
        sweep::remove_retired(&loose.root)?;
        Ok(Self {
            engine: Arc::new(PackedEngine {
                catalog: SharedCatalog::new(catalog),
                generation_reader: Mutex::new(None),
                objects: LooseObjectStore::with_held_parent(
                    root.join("loose-objects"),
                    Arc::clone(&loose.root),
                    OsStr::new("loose-objects"),
                    durability,
                ),
                content: ContentStore::with_held_parent(
                    root.join("loose-content"),
                    Arc::clone(&loose.root),
                    OsStr::new("loose-content"),
                    durability,
                )
                .group_terminal_loose_flush(),
                loose,
                generation_bytes: AtomicU64::new(generation_bytes),
                content_root: root.join("loose-content"),
                loose_threshold,
                durability,
                settled,
                trace,
                epoch: Mutex::default(),
            }),
        })
    }

    /// What the store's files take on disk, kept as they change rather than
    /// measured: segments, the content generation and the loose files. The
    /// catalog's own bookkeeping files are not counted.
    pub fn stored_bytes(&self) -> Result<StoredBytes, ObjectStoreError> {
        let catalog = self.catalog()?;
        let (segments, active_segment) = catalog.segment_bytes();
        let loose = catalog.loose_bytes().map_err(object_catalog_error)?;
        Ok(StoredBytes {
            segments,
            active_segment,
            // Repack stores it while holding the catalog, as here.
            content_generation: self.engine.generation_bytes.load(Ordering::Relaxed),
            loose_objects: loose.objects,
            loose_content: loose.content,
        })
    }

    pub(crate) fn verify_deferred_stage(&self, stage: &crate::PendingRepository) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.engine.durability == Durability::Deferred
            && stage
                .stage_handle()
                .matches(OsStr::new("storage"), self.engine.loose.root.held())?
        {
            return Ok(());
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = stage;
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "packed storage is not held under the private stage",
        ))
    }

    #[must_use]
    pub fn content_store(&self) -> ContentStore {
        ContentStore::with_backend(
            self.engine.content_root.clone(),
            self.engine.clone(),
            self.engine.durability,
        )
    }

    /// Explicitly closes every packed-store file handle and releases its process lock.
    ///
    /// Closing consumes this handle and fails while another object-store clone or a content
    /// adapter still references the same engine. Callers performing a terminal filesystem sync
    /// must drop those handles first so close-time SQLite errors are observable before the sync.
    #[cfg(test)]
    pub(crate) fn test_fail_close_before_finalize(&self) -> Result<(), ObjectStoreError> {
        self.catalog()?
            .test_set_close_failpoint(super::catalog::CloseFailpoint::BeforeFinalize);
        Ok(())
    }

    pub fn close(self) -> Result<(), ObjectStoreError> {
        self.close_with_trace().map(|_| ())
    }

    /// Closes the store and returns its final trace snapshot when tracing was enabled.
    pub fn close_with_trace(
        self,
    ) -> Result<Option<super::PackedStoreTraceSnapshot>, ObjectStoreError> {
        let engine = Arc::try_unwrap(self.engine).map_err(|_| {
            ObjectStoreError::Backend(
                "StillReferenced: packed object/content store handles remain live".into(),
            )
        })?;
        let catalog = engine
            .catalog
            .into_inner()
            .map_err(|_| ObjectStoreError::Backend("packed catalog mutex poisoned".into()))?;
        catalog.close().map_err(object_catalog_error)?;
        Ok(engine.trace.map(|trace| trace.snapshot()))
    }

    /// Plan a whole-repository repack against exact authenticated logical and
    /// physical authority. The returned plan is intentionally single-use.
    pub async fn plan_repack(
        &self,
        publications: &impl PublicationStore,
        options: RepackOptions,
    ) -> Result<RepackPlan, RepackError> {
        if options.max_records == 0 || options.target_segment_bytes == 0 {
            return Err(RepackError::InvalidOptions);
        }
        let repository_head = publications
            .read()
            .map_err(|error| RepackError::Authority(error.to_string()))?;
        let content = self.content_store();
        let reader = RepositoryReader::new(self, &content);
        let envelope = reader
            .validate_envelope(repository_head.envelope)
            .await
            .map_err(|error| RepackError::Authority(error.to_string()))?;
        let (physical_authority, segments, physical_bytes, records, mut inventory) = {
            let mut catalog = self
                .catalog()
                .map_err(|error| RepackError::Corrupt(error.to_string()))?;
            let authority = catalog.physical_authority().map_err(repack_catalog_error)?;
            let (segments, bytes, records) =
                catalog.physical_stats().map_err(repack_catalog_error)?;
            let inventory = catalog.packed_content_ids().map_err(repack_catalog_error)?;
            (authority, segments, bytes, records, inventory)
        };
        let loose_ids = self.engine.loose.content_ids()?;
        for id in &loose_ids {
            let (header, payload) = self.engine.content.read_local_raw_envelope(*id)?;
            if header.codec == crate::codec::Codec::Chunked {
                // Only its manifest is read: its chunks are loose content of their own.
                crate::content_stream::chunk_manifest(*id, header, payload)?;
                continue;
            }
            let first = std::cell::Cell::new(Some(StoredContent::from((header, payload))));
            crate::content_store::resolve_delta_chain(
                *id,
                options.content_limits.max_record_logical_bytes,
                |current| match first.take() {
                    Some(stored) if current == *id => Ok(stored),
                    _ => self.engine.get_stored(current),
                },
            )?;
        }
        inventory.extend(loose_ids);
        let current_manifest =
            read_content_manifest(&self.engine.loose.root, physical_authority.content)?;
        // The selected generation may be the sole physical home of an ID after
        // redundant segment copies are retired. Its authenticated inventory is
        // authoritative for every subsequent repack, not only this generation.
        if let Some(manifest) = &current_manifest {
            inventory.extend(manifest.entries.iter().map(|entry| entry.id));
        }
        inventory.sort_unstable();
        inventory.dedup();
        // `validate_envelope` verified the whole state, so history planning
        // can read its records directly instead of hydrating every view.
        let HistoryPlan {
            metadata: metadata_deltas,
            content: content_history,
        } = plan_history_deltas(
            self,
            envelope.state,
            HistoryPlanLimits {
                metadata_proposals: options.max_records,
                content_pairs: options.content_limits.max_history_pairs,
                content_tips: options.content_limits.max_content_ids,
            },
        )
        .await
        .map_err(|error| RepackError::Corrupt(error.to_string()))?;
        let loose_metadata = self.loose_metadata_inventory()?;
        let prepared_content = plan_content_repack(
            &self.content_store(),
            current_manifest.as_ref(),
            crate::ContentRepackInput {
                content_ids: inventory,
                tips: content_history.tips.into_iter().collect(),
                history: content_history.pairs.into_iter().collect(),
            },
            options.content_limits,
        )
        .map_err(|error| RepackError::Corrupt(error.to_string()))?;
        let content_before = ContentGenerationStats::of(current_manifest.as_ref())?;
        drop(current_manifest);
        let content_bytes = match &prepared_content {
            ContentRepackPlan::NoOp { .. } => 0,
            ContentRepackPlan::Replace(analysis) => analysis.estimated_bytes(),
        };
        let structural_bytes = loose_metadata
            .iter()
            .try_fold(physical_bytes, |sum, record| {
                sum.checked_add(record.logical_length)
                    .ok_or_else(|| RepackError::Corrupt("structural estimate overflow".into()))
            })?;
        let locator_bytes = records
            .checked_mul(80)
            .ok_or_else(|| RepackError::Corrupt("locator estimate overflow".into()))?;
        let temporary = structural_bytes
            .checked_add(content_bytes)
            .and_then(|value| value.checked_add(locator_bytes))
            .ok_or_else(|| RepackError::Corrupt("temporary estimate overflow".into()))?;
        let _ = segments;
        Ok(RepackPlan {
            physical_authority,
            repository_head,
            options,
            prepared_content,
            content_before,
            metadata_deltas,
            loose_metadata,
            estimated_replacement_structural_bytes: structural_bytes,
            estimated_replacement_content_bytes: content_bytes,
            estimated_locator_manifest_bytes: locator_bytes,
            estimated_temporary_bytes: temporary,
        })
    }

    pub fn execute_repack(
        &self,
        publications: &LocalPublicationStore,
        plan: RepackPlan,
    ) -> Result<RepackReport, RepackError> {
        publications.with_repack_authority(plan.repository_head, || self.execute_bound_repack(plan))
    }

    fn execute_bound_repack(&self, plan: RepackPlan) -> Result<RepackReport, RepackError> {
        // Bind authority before expensive generation, then generate/stage only
        // after the caller's capacity gate has admitted execution.
        {
            let mut catalog = self
                .catalog()
                .map_err(|error| RepackError::Corrupt(error.to_string()))?;
            if catalog.physical_authority().map_err(repack_catalog_error)?
                != plan.physical_authority
            {
                return Err(RepackError::StaleAuthority);
            }
            catalog.prepare_write().map_err(repack_catalog_error)?;
        }
        let RepackPlan {
            physical_authority,
            repository_head,
            options,
            prepared_content,
            content_before,
            metadata_deltas,
            loose_metadata,
            estimated_replacement_content_bytes,
            estimated_temporary_bytes,
            ..
        } = plan;
        // Each manifest copy is dropped as soon as the next step owns one: the
        // prepared generation is staged, then released before the staged
        // generation is read back and authenticated.
        let replacement_content = match prepared_content {
            ContentRepackPlan::NoOp { .. } => {
                if physical_authority.content == super::catalog::no_content_generation() {
                    return Err(RepackError::Corrupt(
                        "content without a selected generation cannot produce a no-op content plan"
                            .into(),
                    ));
                }
                physical_authority.content
            }
            ContentRepackPlan::Replace(analysis) => {
                let prepared = prepare_content_repack(&self.content_store(), analysis)
                    .map_err(|error| RepackError::Corrupt(error.to_string()))?;
                let catalog = self
                    .catalog()
                    .map_err(|error| RepackError::Corrupt(error.to_string()))?;
                if catalog.physical_authority().map_err(repack_catalog_error)? != physical_authority
                    || Some(prepared.manifest.generation)
                        == selected_number(catalog.content_generation())
                {
                    return Err(RepackError::StaleAuthority);
                }
                stage_content_generation(&self.engine.loose.root, &prepared)?
            }
        };
        let mut catalog = self
            .catalog()
            .map_err(|error| RepackError::Corrupt(error.to_string()))?;
        // Authenticate the staged replacement before the catalog may omit segment
        // content records. The manifest passed below is capability data derived
        // from this full pack scan, never a caller-supplied generation token.
        let replacement =
            SelectedContentGeneration::open(&self.engine.loose.root, replacement_content)?;
        let validated_content = replacement
            .as_ref()
            .map(SelectedContentGeneration::validate)
            .transpose()?;
        let loose_objects = &self.engine.objects;
        let mut read_loose = |digest: [u8; 32]| {
            loose_objects
                .read_verified(ObjectId::from_digest(digest))
                .map(|object| object.canonical_bytes.to_vec())
                .map_err(|_| CatalogError::Corrupt("loose metadata vanished or changed"))
        };
        if let Some(replacement) = &replacement {
            replacement.verify_namespace(&self.engine.loose.root)?;
        }
        let report = match catalog.repack_structural(
            super::catalog::CatalogRepackOptions {
                max_records: options.max_records,
                target_segment_bytes: options.target_segment_bytes,
            },
            replacement_content,
            validated_content.as_ref().map(|manifest| {
                super::catalog::ValidatedContentGeneration::after_pack_verification(
                    replacement_content,
                    manifest,
                )
            }),
            physical_authority,
            MetadataRepackInput {
                bases: &metadata_deltas.bases,
                loose: &loose_metadata,
                read_loose: &mut read_loose,
            },
        ) {
            Ok(report) => report,
            Err(error) => {
                // Stale authority precedes publication. A no-op content plan
                // produced no stage, and its token may still be selected.
                // Other errors can be post-commit and are recovered on reopen.
                if matches!(error, CatalogError::RepackStaleAuthority)
                    && replacement_content != physical_authority.content
                    && Some(replacement_content.generation)
                        != selected_number(catalog.content_generation())
                {
                    remove_staged_content_generation(&self.engine.loose.root, replacement_content)?;
                }
                return Err(repack_catalog_error(error));
            }
        };
        // This runs while `catalog` still holds the process-exclusive catalog
        // lock. It intentionally does not alter catalog authority; failures are
        // returned after the new head is durable and retried by `open`.
        retire_repacked_content(
            &mut catalog,
            &self.engine.loose,
            replacement_content,
            validated_content.as_ref(),
        )?;
        if let Some(files) = replacement
            .as_ref()
            .map(SelectedContentGeneration::stamps)
            .transpose()?
            .flatten()
        {
            record_content_generation_check(
                &replacement
                    .as_ref()
                    .expect("stamps require a generation")
                    .parent,
                &ContentGenerationCheck {
                    generation: replacement_content,
                    files,
                },
            )?;
        }
        self.engine.generation_bytes.store(
            generation_bytes(&self.engine.loose.root, replacement_content)?,
            Ordering::Relaxed,
        );
        let content_after = ContentGenerationStats::of(validated_content.as_ref())?;
        drop(validated_content);
        // Same lock and timing: every absorbed object is in the durable head's
        // segments, so its loose file is only a redundant copy now.
        let mut retirement = catalog
            .track_loose_retirement()
            .map_err(repack_catalog_error)?;
        let recorded = catalog
            .intend_loose_removals(LooseKind::Object, &report.absorbed_loose, &mut retirement)
            .map_err(repack_catalog_error)?;
        let barrier = catalog.loose_namespace_barrier("store.packed-loose-object.retire")?;
        self.engine
            .loose
            .retire(LooseKind::Object, &recorded, None, barrier.as_ref())?;
        finish_loose_retirement(barrier, &recorded)?;
        settle_removed_loose(&mut catalog, LooseKind::Object, &recorded)
            .map_err(repack_catalog_error)?;
        retirement.finish();
        // The old generation's packs are retired only when a new one replaced it.
        let content_bytes_retired = if replacement_content == physical_authority.content {
            0
        } else {
            content_before.bytes
        };
        Ok(RepackReport {
            no_op: report.no_op,
            physical_generation_before: report.generation_before,
            physical_generation_after: report.generation_after,
            segments_before: report.segments_before,
            segments_after: report.segments_after,
            physical_bytes_before: report
                .physical_bytes_before
                .checked_add(content_before.bytes)
                .ok_or_else(|| RepackError::Corrupt("report byte count overflow".into()))?,
            physical_bytes_after: report
                .physical_bytes_after
                .checked_add(content_after.bytes)
                .ok_or_else(|| RepackError::Corrupt("report byte count overflow".into()))?,
            repository_generation: repository_head.generation,
            envelope_before: repository_head.envelope,
            envelope_after: repository_head.envelope,
            structural_record_count: report.structural_records,
            content_record_count: content_after
                .full
                .checked_add(content_after.delta)
                .ok_or_else(|| RepackError::Corrupt("report record count overflow".into()))?,
            full_content_before: content_before.full,
            full_content_after: content_after.full,
            delta_content_before: content_before.delta,
            delta_content_after: content_after.delta,
            max_delta_depth_before: content_before.max_depth,
            max_delta_depth_after: content_after.max_depth,
            metadata_delta_records: report.delta_records,
            max_metadata_delta_depth: report.max_delta_depth,
            loose_metadata_absorbed: report.absorbed_loose.len() as u64,
            estimated_temporary_bytes,
            bytes_written: report
                .bytes_written
                .checked_add(estimated_replacement_content_bytes)
                .ok_or_else(|| RepackError::Corrupt("report written byte count overflow".into()))?,
            bytes_retired: report
                .bytes_retired
                .checked_add(content_bytes_retired)
                .ok_or_else(|| RepackError::Corrupt("report retired byte count overflow".into()))?,
            validated: true,
        })
    }

    /// Every loose metadata object, verified, as repack inventory.
    /// `record`, as a segment index lists it, in the form the inventory gives.
    fn stored_record(record: ListedRecord) -> Result<Option<StoredRecord>, ObjectStoreError> {
        Ok(match record.namespace {
            super::segment::METADATA_NAMESPACE => Some(StoredRecord::Object {
                id: ObjectId::from_digest(record.digest),
                kind: ObjectKind::from_code(record.kind).ok_or_else(|| {
                    ObjectStoreError::Integrity(format!(
                        "a segment lists an object of unknown kind {}",
                        record.kind
                    ))
                })?,
                bytes: record.logical_length,
            }),
            super::segment::CONTENT_NAMESPACE => Some(StoredRecord::Content {
                id: wheat_core::ContentId::from_digest(record.digest),
                bytes: record.logical_length,
            }),
            _ => None,
        })
    }

    fn loose_metadata_inventory(&self) -> Result<Vec<LooseMetadataRecord>, RepackError> {
        let loose = &self.engine.objects;
        let ids = loose
            .list_ids()
            .map_err(|error| RepackError::Corrupt(error.to_string()))?;
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            let object = loose
                .read_verified(id)
                .map_err(|error| RepackError::Corrupt(error.to_string()))?;
            records.push(LooseMetadataRecord {
                digest: *id.as_bytes(),
                kind: object.kind as u16,
                logical_length: object.canonical_bytes.len() as u64,
            });
        }
        Ok(records)
    }

    /// The catalog for anything but a read or a put: waits for any append to finish.
    #[cfg(all(test, target_os = "macos"))]
    pub(in crate::packed) fn test_catalog(&self) -> Result<ExclusiveCatalog<'_>, ObjectStoreError> {
        self.catalog()
    }

    fn catalog(&self) -> Result<ExclusiveCatalog<'_>, ObjectStoreError> {
        self.engine
            .catalog
            .exclusive()
            .map_err(object_catalog_error)
    }

    /// Checks `objects` and stores the ones too large for a segment as loose files.
    /// Returns the catalog records of the rest, for the caller to append, and the
    /// loose files added.
    async fn object_records<'o>(
        &self,
        objects: &'o [(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(Vec<CheckedRecord<'o>>, AddedFiles), ObjectStoreError> {
        if let Some(trace) = &self.engine.trace {
            trace.object_put_batch(
                objects.len(),
                objects.iter().map(|(_, bytes)| bytes.len()).sum(),
            );
        }
        let mut unique = BTreeMap::new();
        for (id, bytes) in objects {
            unique.insert(*id, CheckedRecord::object(*id, bytes)?);
        }
        let mut records = Vec::new();
        let mut loose = Vec::new();
        for (id, record) in unique {
            if record.bytes.len() > self.engine.loose_threshold {
                loose.push((id, record.bytes.to_vec()));
            } else {
                records.push(record);
            }
        }
        if loose.is_empty() {
            return Ok((records, Vec::new()));
        }
        let ids = loose
            .iter()
            .map(|(id, _)| *id.as_bytes())
            .collect::<Vec<_>>();
        let (mut admission, recorded) = self
            .engine
            .intend_loose_writes(LooseKind::Object, &ids)
            .map_err(object_catalog_error)?;
        let written = self.engine.objects.put_batch(&loose, concurrency).await;
        let settled = self.engine.finish_loose_write(
            &mut admission,
            LooseKind::Object,
            &recorded,
            written,
            object_catalog_error,
        );
        Ok((records, settled?))
    }
}

fn repack_catalog_error(error: CatalogError) -> RepackError {
    match error {
        CatalogError::Io(error) => RepackError::Io(error),
        CatalogError::RepackUnsupported | CatalogError::Poisoned => RepackError::Unsupported,
        CatalogError::RepackInventoryLimit { limit } => RepackError::InventoryLimit { limit },
        CatalogError::RepackStaleAuthority => RepackError::StaleAuthority,
        error => RepackError::Corrupt(error.to_string()),
    }
}

/// Authenticates every shard pack of the generation selected by the catalog
/// before it becomes authoritative for retirement. Each shard is one
/// sequential, bounded-buffer scan: it neither seeks per entry nor
/// materializes envelopes, so a 206k-entry / 120 MiB generation costs
/// O(pack bytes + entries) I/O and O(64 KiB) scratch. Returns the
/// authenticated manifest so callers need not read it a second time.
/// Reads the selected content generation whole and retires the loose content it
/// covers, unless the store did both before and the generation's files are as
/// they were then (see [`ContentGenerationCheck`]). Every read of a generation's
/// envelope still checks its digest, so this guards against files damaged or
/// replaced while the store was closed.
struct SelectedContentGeneration {
    parent: PrivateDirectory,
    directory: PrivateDirectory,
    index: ContentGenerationIndex,
}

impl SelectedContentGeneration {
    fn open(
        root: &PrivateDirectory,
        authority: PhysicalContentGeneration,
    ) -> Result<Option<Self>, RepackError> {
        if selected_number(authority).is_none() {
            return Ok(None);
        }
        let parent = root.open_child(OsStr::new("content-generations"))?;
        let index =
            read_content_generation_index_in(&parent, authority).map_err(generation_error)?;
        let directory = parent.open_child(OsStr::new(&authority.generation.to_string()))?;
        Ok(Some(Self {
            parent,
            directory,
            index,
        }))
    }

    fn manifest(&self) -> Result<ContentGenerationManifest, RepackError> {
        read_content_generation_shards_in(&self.directory, &self.index).map_err(generation_error)
    }

    fn verify_namespace(&self, root: &PrivateDirectory) -> io::Result<()> {
        root.verify_child(OsStr::new("content-generations"), &self.parent)?;
        self.parent.verify_child(
            OsStr::new(&self.index.generation.to_string()),
            &self.directory,
        )
    }
}

fn generation_error(error: crate::ContentRepackError) -> RepackError {
    match error {
        crate::ContentRepackError::Io(error) => RepackError::Io(error),
        error => RepackError::Corrupt(error.to_string()),
    }
}

/// Authenticate copied generation packs without writing the normal open's
/// check marker or retiring any carried payload.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn validate_staged_content_generation(
    root: &PrivateDirectory,
    authority: PhysicalContentGeneration,
) -> Result<(), ObjectStoreError> {
    let verify = || {
        if let Some(selected) = SelectedContentGeneration::open(root, authority)? {
            selected.validate()?;
            selected.verify_namespace(root)?;
        }
        Ok(())
    };
    verify().map_err(|error| match error {
        RepackError::Io(error) => ObjectStoreError::Io(error),
        error => ObjectStoreError::Integrity(error.to_string()),
    })
}

fn check_content_generation(
    catalog: &mut PackedCatalog,
    loose: &LooseDirectories,
    held_root: &PrivateDirectory,
    generation: PhysicalContentGeneration,
) -> Result<(), RepackError> {
    let Some(selected) = SelectedContentGeneration::open(held_root, generation)? else {
        return retire_repacked_content(catalog, loose, generation, None);
    };
    // Stamped before the read, so a file changed during it differs next time.
    let stamps = selected.stamps()?;
    if let Some(files) = &stamps
        && recorded_content_generation_check(&selected.parent)
            .is_some_and(|check| check.generation == generation && check.files == *files)
    {
        selected.verify_namespace(held_root)?;
        return retire_stale_generations(catalog, held_root, selected_number(generation));
    }
    let manifest = selected.validate()?;
    selected.verify_namespace(held_root)?;
    retire_repacked_content(catalog, loose, generation, Some(&manifest))?;
    if let Some(files) = stamps {
        record_content_generation_check(
            &selected.parent,
            &ContentGenerationCheck { generation, files },
        )?;
    }
    Ok(())
}

/// How long before it is stamped a file must have last changed for its stamp to
/// tell later changes apart. File systems keep modification times in coarse steps
/// (a few milliseconds on ext4, two seconds on FAT), and a write within the step
/// of the stamped one would keep its time.
const SETTLED_FILE_AGE: Duration = Duration::from_secs(2);

/// The stamps of `generation`'s shard files, each shard's manifest then its pack.
/// `None` when there is no generation, or when a file has no modification time or
/// changed too recently for its stamp to tell later changes apart.
impl SelectedContentGeneration {
    fn stamps(&self) -> Result<Option<Vec<FileStamp>>, RepackError> {
        let Some(settled) = SystemTime::now().checked_sub(SETTLED_FILE_AGE) else {
            return Ok(None);
        };
        let mut stamps = Vec::with_capacity(self.index.shards.len() * 2);
        for shard in 0..self.index.shards.len() {
            for leaf in [
                content_generation_shard_manifest_leaf(shard),
                content_generation_shard_pack_leaf(shard),
            ] {
                let file = self.directory.read_file(OsStr::new(&leaf))?;
                let metadata = file.metadata()?;
                let Some(modified) = metadata.modified().ok().filter(|time| *time < settled) else {
                    return Ok(None);
                };
                let Some(modified_nanos) = modified
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()
                    .and_then(|since| u64::try_from(since.as_nanos()).ok())
                else {
                    return Ok(None);
                };
                stamps.push(FileStamp {
                    length: metadata.len(),
                    modified_nanos,
                });
            }
        }
        Ok(Some(stamps))
    }
}

#[cfg(all(test, unix))]
fn content_generation_check_path(root: &Path) -> PathBuf {
    root.join("content-generations")
        .join(super::files::CONTENT_GENERATION_CHECK_FILE)
}

/// The store's [`ContentGenerationCheck`]. A missing or unreadable one is none: it
/// only spares a read.
fn recorded_content_generation_check(
    directory: &PrivateDirectory,
) -> Option<ContentGenerationCheck> {
    let mut bytes = Vec::new();
    directory
        .read_file(OsStr::new(super::files::CONTENT_GENERATION_CHECK_FILE))
        .ok()?
        .read_to_end(&mut bytes)
        .ok()?;
    wheat_core::decode_content_generation_check(&bytes).ok()
}

/// Replaces the store's [`ContentGenerationCheck`]. Not synced: a check lost or torn
/// by a crash only costs the next open a full read.
fn record_content_generation_check(
    directory: &PrivateDirectory,
    check: &ContentGenerationCheck,
) -> Result<(), RepackError> {
    let bytes = wheat_core::encode_content_generation_check(check)
        .map_err(|error| RepackError::Corrupt(error.to_string()))?;
    let temporary = OsStr::new(super::files::CONTENT_GENERATION_CHECK_PARTIAL);
    // The catalog lock serializes producers. A crashed check can leave a
    // temporary entry; unlink the name without opening its former contents.
    match directory.unlink(temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    directory.create_file(temporary)?.write_all(&bytes)?;
    directory.replace(
        temporary,
        OsStr::new(super::files::CONTENT_GENERATION_CHECK_FILE),
    )?;
    Ok(())
}

impl SelectedContentGeneration {
    fn validate(&self) -> Result<ContentGenerationManifest, RepackError> {
        let manifest = self.manifest()?;
        let mut header_bytes = [0; crate::codec::ENVELOPE_HEADER_LEN];
        let mut payload = [0u8; 64 * 1024];
        for shard in 0..manifest.shard_count() {
            let file = self
                .directory
                .read_file(OsStr::new(&content_generation_shard_pack_leaf(shard)))?;
            let pack_length = file.metadata()?.len();
            let mut pack = BufReader::with_capacity(64 * 1024, file);
            let mut expected_offset = 0u64;
            // Manifest entries are ordered by ContentId for lookups, whereas
            // envelopes are packed in dependency/production order. Sort references,
            // not bodies, before the one sequential authentication pass.
            let mut physical = manifest.shard_entries(shard).iter().collect::<Vec<_>>();
            physical.sort_unstable_by_key(|entry| entry.pack_offset);

            for entry in physical {
                // Manifest decoding proves IDs are strictly ordered and unique; this
                // offset-order scan proves exact physical coverage without gaps/overlap.
                if entry.pack_offset != expected_offset {
                    return Err(RepackError::Corrupt(
                        "content generation entries are not contiguous".into(),
                    ));
                }
                let length = usize::try_from(entry.physical_length).map_err(|_| {
                    RepackError::Corrupt("content envelope exceeds address space".into())
                })?;
                if length < header_bytes.len() {
                    return Err(RepackError::Corrupt(
                        "content envelope is shorter than its header".into(),
                    ));
                }
                pack.read_exact(&mut header_bytes)?;
                let header =
                    crate::codec::parse_envelope_header(&header_bytes).map_err(|error| {
                        RepackError::Corrupt(format!("content envelope header: {error}"))
                    })?;
                header
                    .validate(
                        entry.physical_length,
                        crate::codec::HARD_LOGICAL_RECORD_BYTES,
                    )
                    .map_err(|error| {
                        RepackError::Corrupt(format!("content envelope metadata: {error}"))
                    })?;
                if header.logical_length != entry.logical_length {
                    return Err(RepackError::Corrupt(
                        "content envelope logical length differs from manifest".into(),
                    ));
                }
                let mut digest = blake3::Hasher::new();
                digest.update(&header_bytes);
                let mut remaining = length - header_bytes.len();
                let mut delta_base = None;
                while remaining != 0 {
                    let take = remaining.min(payload.len());
                    pack.read_exact(&mut payload[..take])?;
                    digest.update(&payload[..take]);
                    if delta_base.is_none() && header.codec.is_delta() {
                        let base_len = crate::delta::BASE_REFERENCE_SIZE;
                        if take >= base_len {
                            delta_base = Some(ContentId::from_digest(
                                payload[..base_len].try_into().unwrap(),
                            ));
                        }
                    }
                    remaining -= take;
                }
                if digest.finalize().as_bytes() != &entry.envelope_digest {
                    return Err(RepackError::Corrupt(
                        "content envelope digest differs from manifest".into(),
                    ));
                }
                if delta_base != entry.delta_base {
                    return Err(RepackError::Corrupt(
                        "content delta base differs from manifest".into(),
                    ));
                }
                if let Some(base) = entry.delta_base {
                    // A base may live in any shard of the same generation.
                    let base_entry = manifest
                        .entries
                        .binary_search_by_key(&base, |candidate| candidate.id)
                        .ok()
                        .map(|index| &manifest.entries[index])
                        .ok_or_else(|| {
                            RepackError::Corrupt(
                                "content delta base is absent from generation".into(),
                            )
                        })?;
                    if base_entry.delta_depth.checked_add(1) != Some(entry.delta_depth) {
                        return Err(RepackError::Corrupt(
                            "content delta depth differs from its base".into(),
                        ));
                    }
                } else if entry.delta_depth != 0 || header.codec.is_delta() {
                    return Err(RepackError::Corrupt(
                        "content delta metadata is inconsistent".into(),
                    ));
                }
                expected_offset = expected_offset
                    .checked_add(entry.physical_length)
                    .ok_or_else(|| RepackError::Corrupt("content pack bounds overflow".into()))?;
            }
            if expected_offset != pack_length {
                return Err(RepackError::Corrupt(
                    "content generation pack length mismatch".into(),
                ));
            }
        }
        Ok(manifest)
    }
}

fn read_content_manifest(
    root: &PrivateDirectory,
    generation: PhysicalContentGeneration,
) -> Result<Option<ContentGenerationManifest>, RepackError> {
    SelectedContentGeneration::open(root, generation)?
        .as_ref()
        .map(SelectedContentGeneration::manifest)
        .transpose()
}

/// Write `prepared` as a new content generation and return its authority.
fn stage_content_generation(
    held_root: &PrivateDirectory,
    prepared: &PreparedContentGeneration,
) -> Result<PhysicalContentGeneration, RepackError> {
    let corrupt = |error: crate::ContentRepackError| RepackError::Corrupt(error.to_string());
    let manifest = &prepared.manifest;
    manifest.verify().map_err(corrupt)?;
    let directory = Path::new("content-generations");
    let (parent, _) = held_root.ensure_child(OsStr::new("content-generations"))?;
    remove_partial_generation(&parent, manifest.generation)?;
    let generation_name = manifest.generation.to_string();
    let held_generation = parent.create_directory(OsStr::new(&generation_name))?;
    // Production is grouped by shard, so each pack is written once, in
    // order, and made durable before the next is opened: one fsync per
    // shard, independent of the item count within it.
    let mut open: Option<(usize, File, u64)> = None;
    let mut finished = 0usize;
    for envelope in prepared.envelopes().map_err(corrupt)? {
        let envelope = envelope.map_err(corrupt)?;
        let index = manifest
            .entries
            .binary_search_by_key(&envelope.id, |entry| entry.id)
            .map_err(|_| {
                RepackError::Corrupt("staged content ID is absent from manifest".into())
            })?;
        let entry = &manifest.entries[index];
        let shard = ContentGenerationManifest::shard_of(index);
        if open
            .as_ref()
            .is_none_or(|(current, _, _)| *current != shard)
        {
            if let Some((_, pack, _)) = open.take() {
                crate::publication_fault::before("packed.content-generation.shard-pack-sync")?;
                pack.sync_all()?;
                finished += 1;
            }
            if shard != finished {
                return Err(RepackError::Corrupt(
                    "staged content is not grouped by shard".into(),
                ));
            }
            let path = content_generation_shard_pack_path(directory, manifest.generation, shard);
            open = Some((
                shard,
                held_generation.create_file(path.file_name().expect("shard file name"))?,
                0,
            ));
        }
        let (_, pack, pack_offset) = open.as_mut().expect("a shard pack is open");
        if entry.pack_offset != *pack_offset
            || u64::try_from(envelope.bytes.len()).ok() != Some(entry.physical_length)
            || blake3::hash(&envelope.bytes).as_bytes() != &entry.envelope_digest
        {
            return Err(RepackError::Corrupt(
                "staged content envelope differs from manifest".into(),
            ));
        }
        pack.write_all(&envelope.bytes)?;
        *pack_offset = pack_offset
            .checked_add(entry.physical_length)
            .ok_or_else(|| RepackError::Corrupt("content pack offset overflow".into()))?;
    }
    if let Some((_, pack, _)) = open.take() {
        crate::publication_fault::before("packed.content-generation.shard-pack-sync")?;
        pack.sync_all()?;
        finished += 1;
    }
    if finished != manifest.shard_count() {
        return Err(RepackError::Corrupt(
            "staged content does not cover every shard".into(),
        ));
    }
    for shard in 0..manifest.shard_count() {
        let path = content_generation_shard_manifest_path(directory, manifest.generation, shard);
        let mut file =
            held_generation.create_file(path.file_name().expect("shard manifest name"))?;
        file.write_all(&manifest.encode_shard(shard).map_err(corrupt)?)?;
        crate::publication_fault::before("packed.content-generation.shard-manifest-sync")?;
        file.sync_all()?;
    }
    held_generation.sync()?;
    // The index names every shard by digest and is written last. Finishing
    // its namespace barrier also settles the already-synced shard directory
    // before the caller lets the catalog select the generation.
    let index = manifest.index().map_err(corrupt)?;
    if index.manifest_digest != manifest.manifest_digest {
        return Err(RepackError::Corrupt(
            "staged content index differs from manifest".into(),
        ));
    }
    let encoded = index.encoded().map_err(corrupt)?;
    let digest = *blake3::hash(&encoded).as_bytes();
    let path = content_generation_index_path(directory, manifest.generation, &digest);
    let mut file = parent.create_file(path.file_name().expect("generation index name"))?;
    file.write_all(&encoded)?;
    crate::publication_fault::before("packed.content-generation.index-sync")?;
    #[cfg(not(target_os = "macos"))]
    file.sync_all()?;
    let barrier = crate::PublicationBarrier::new("store.content-generation.stage", &file)?;
    barrier.check_private_directory(&held_generation)?;
    barrier.check_private_directory(held_root)?;
    barrier.mutated();
    barrier.sync_private_directory(&parent)?;
    // Whether new or already visible, the enclosing link may be unsynced
    // after a previous failure. Retry it before the catalog can select this
    // generation. The index remains the witness until that boundary finishes.
    crate::publication_fault::before("packed.content-generation.enclosing-root-sync")?;
    barrier.sync_private_directory(held_root)?;
    barrier.finish()?.acknowledge();
    Ok(PhysicalContentGeneration {
        generation: manifest.generation,
        manifest: digest,
    })
}

/// Parse `{generation}-{hex digest}.manifest`: a top-level index file name.
fn parse_index_file_name(name: &str) -> Option<(u64, &str)> {
    let (generation, digest) = name.strip_suffix(".manifest")?.split_once('-')?;
    let generation = generation.parse::<u64>().ok()?;
    (digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some((generation, digest))
}

/// Authenticate a regular index reached relative to the held generations directory.
fn authenticated_index(
    parent: &PrivateDirectory,
    name: &OsStr,
    generation: u64,
    digest: &str,
) -> Result<Option<(ContentGenerationIndex, File)>, RepackError> {
    let Some(mut file) = if_present(parent.read_file(name))? else {
        return Ok(None);
    };
    let mut encoded = Vec::new();
    file.read_to_end(&mut encoded)?;
    if hex::encode(blake3::hash(&encoded).as_bytes()) != digest {
        return Ok(None);
    }
    Ok(ContentGenerationIndex::decode(&encoded)
        .ok()
        .filter(|index| index.generation == generation)
        .map(|index| (index, file)))
}

fn shard_number(name: &str) -> Option<usize> {
    let rest = name.strip_prefix("shard-")?;
    let number = rest
        .strip_suffix(".manifest")
        .or_else(|| rest.strip_suffix(".pack"))?;
    (number.len() == 6 && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| number.parse().expect("six ASCII digits"))
}

/// Snapshot only the allowed leaves. Do not recursively remove a tree based
/// on this check: an unreviewed name arriving later must survive cleanup.
fn generation_shards(
    child: &PrivateDirectory,
    index: Option<&ContentGenerationIndex>,
) -> io::Result<Option<Vec<String>>> {
    let mut shards = Vec::new();
    let mut owned = true;
    child.names(|name, _, is_file| {
        if let Some(text) = name.to_str().filter(|_| is_file)
            && shard_number(text).is_some_and(|shard| index.is_none_or(|i| shard < i.shards.len()))
        {
            shards.push(text.to_owned());
        } else {
            owned = false;
        }
        Ok(())
    })?;
    Ok(owned.then_some(shards))
}

fn generation_parent(root: &PrivateDirectory) -> io::Result<Option<PrivateDirectory>> {
    if_present(root.open_child(OsStr::new("content-generations")))
}

fn unlink_shards(child: &PrivateDirectory, shards: &[String]) -> io::Result<()> {
    for shard in shards {
        if_present(child.unlink(OsStr::new(shard)))?;
    }
    child.sync()
}

/// The on-disk size of `generation`'s index and shard files; 0 when none is selected.
fn generation_bytes(
    root: &PrivateDirectory,
    generation: PhysicalContentGeneration,
) -> io::Result<u64> {
    if generation == super::catalog::no_content_generation() {
        return Ok(0);
    }
    let parent = root.open_child(OsStr::new("content-generations"))?;
    let index = content_generation_index_leaf(generation.generation, &generation.manifest);
    let mut bytes = parent
        .regular_file_len(OsStr::new(&index))?
        .ok_or(io::ErrorKind::NotFound)?;
    let directory = parent.open_child(OsStr::new(&generation.generation.to_string()))?;
    directory.names(|name, _, is_file| {
        if is_file && let Some(length) = directory.regular_file_len(name)? {
            bytes = bytes.saturating_add(length);
        }
        Ok(())
    })?;
    Ok(bytes)
}

fn selected_number(generation: PhysicalContentGeneration) -> Option<u64> {
    (generation != super::catalog::no_content_generation()).then_some(generation.generation)
}

/// Removes generation directories left before an authenticated index was
/// published. Foreign debris is left alone. Keep the numeric shell until
/// invalid indexes are durably gone so a crash cannot strand them.
fn remove_partial_generations<T>(
    root: &PrivateDirectory,
    retained: Option<u64>,
    state: &mut T,
    mut before_retire: impl FnMut(&mut T) -> Result<(), RepackError>,
    flush_device: impl Fn(&T) -> io::Result<()>,
) -> Result<(), RepackError> {
    let Some(parent) = generation_parent(root)? else {
        return Ok(());
    };
    let mut directories = Vec::new();
    let mut indexes: HashMap<u64, Vec<String>> = HashMap::new();
    parent.names(|name, is_dir, is_file| {
        let Some(text) = name.to_str() else {
            return Ok(());
        };
        if is_dir {
            if let Ok(generation) = text.parse::<u64>()
                && Some(generation) != retained
                && generation.to_string() == text
            {
                directories.push((generation, text.to_owned()));
            }
        } else if is_file
            && let Some((generation, _)) = parse_index_file_name(text)
            && Some(generation) != retained
        {
            indexes.entry(generation).or_default().push(text.to_owned());
        }
        Ok(())
    })?;
    for (generation, name) in directories {
        let name = OsStr::new(&name);
        let Some(child) = if_present(parent.open_child(name))? else {
            continue;
        };
        let named_by = indexes.get(&generation).map_or(&[][..], Vec::as_slice);
        let mut authenticated = false;
        for index_name in named_by {
            let (_, digest) = parse_index_file_name(index_name).expect("classified index");
            if authenticated_index(&parent, OsStr::new(index_name), generation, digest)?.is_some() {
                authenticated = true;
                break;
            }
        }
        if authenticated {
            continue;
        }
        if let Some(shards) = generation_shards(&child, None)? {
            before_retire(state)?;
            parent.verify_child(name, &child)?;
            unlink_shards(&child, &shards)?;
            if !named_by.is_empty() {
                parent.verify_child(name, &child)?;
                for index in named_by {
                    if_present(parent.unlink(OsStr::new(index)))?;
                }
                parent.sync()?;
                flush_device(state)?;
                generation_cleanup_cut("partial-indexes-durable")?;
            }
            parent.remove_empty_directory(name, &child)?;
            parent.sync()?;
        }
    }
    Ok(())
}

/// Free a staging slot only if prior publication evidence authenticates the
/// existing payload. The caller has checked this slot is not selected.
fn remove_partial_generation(
    parent: &PrivateDirectory,
    generation: u64,
) -> Result<(), RepackError> {
    let name = generation.to_string();
    let name = OsStr::new(&name);
    let indexes = generation_index_names(parent, |named| named == generation)?;
    for index_name in indexes {
        let (_, digest) = parse_index_file_name(&index_name).expect("classified index");
        remove_indexed_generation(
            parent,
            OsStr::new(&index_name),
            generation,
            digest,
            &mut || Ok(()),
        )?;
    }
    if if_present(parent.open_child(name))?.is_some() {
        return Err(RepackError::Corrupt(format!(
            "refusing to delete unauthenticated content generation {generation}"
        )));
    }
    Ok(())
}

fn generation_index_names(
    parent: &PrivateDirectory,
    mut include: impl FnMut(u64) -> bool,
) -> io::Result<Vec<String>> {
    let mut indexes = Vec::new();
    parent.names(|name, _, is_file| {
        if let Some(name) = name.to_str().filter(|_| is_file)
            && let Some((generation, _)) = parse_index_file_name(name)
            && include(generation)
        {
            indexes.push(name.to_owned());
        }
        Ok(())
    })?;
    Ok(indexes)
}

fn remove_staged_content_generation(
    root: &PrivateDirectory,
    generation: PhysicalContentGeneration,
) -> Result<(), RepackError> {
    let Some(parent) = generation_parent(root)? else {
        return Ok(());
    };
    let digest = hex::encode(generation.manifest);
    let name = format!("{}-{digest}.manifest", generation.generation);
    remove_indexed_generation(
        &parent,
        OsStr::new(&name),
        generation.generation,
        &digest,
        &mut || Ok(()),
    )
}

fn remove_indexed_generation(
    parent: &PrivateDirectory,
    index_name: &OsStr,
    generation: u64,
    digest: &str,
    before_retire: &mut impl FnMut() -> Result<(), RepackError>,
) -> Result<(), RepackError> {
    let Some((index, evidence)) = authenticated_index(parent, index_name, generation, digest)?
    else {
        return Ok(());
    };
    let generation_name = generation.to_string();
    let name = OsStr::new(&generation_name);
    match parent.open_child(name) {
        Ok(child) => {
            // A prior interruption may have removed any subset of the shards.
            let Some(shards) = generation_shards(&child, Some(&index))? else {
                return Ok(());
            };
            before_retire()?;
            parent.verify_child(name, &child)?;
            unlink_shards(&child, &shards)?;
            parent.remove_empty_directory(name, &child)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => before_retire()?,
        // A non-directory numeric entry is not evidence of our ownership.
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    // Persist the numeric child removal (including absence from an interrupted
    // attempt) before dropping the index that attests to its ownership.
    parent.sync()?;
    #[cfg(target_os = "macos")]
    crate::durability::full_sync(&evidence)?;
    generation_cleanup_cut("indexed-child-durable")?;
    parent.unlink_open_file(index_name, &evidence)?;
    parent.sync()?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    static GENERATION_CLEANUP_CUT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

fn generation_cleanup_cut(_phase: &str) -> io::Result<()> {
    #[cfg(test)]
    if GENERATION_CLEANUP_CUT.with(|cut| cut.get() == Some(_phase)) {
        return Err(io::Error::other("interrupted generation cleanup"));
    }
    Ok(())
}

fn finish_loose_retirement(
    barrier: Option<crate::PublicationBarrier<'_>>,
    ids: &[[u8; 32]],
) -> io::Result<()> {
    if !ids.is_empty()
        && let Some(barrier) = barrier
    {
        barrier.finish()?.acknowledge();
    }
    Ok(())
}

pub(super) fn settle_removed_loose(
    catalog: &mut PackedCatalog,
    kind: LooseKind,
    removed: &[[u8; 32]],
) -> Result<(), CatalogError> {
    if removed.is_empty() {
        return Ok(());
    }
    let files: Vec<_> = removed.iter().map(|&id| (id, None)).collect();
    catalog.settle_loose(kind, &files)
}

/// Retires only content whose replacement is already named by the committed
/// catalog head. Callers hold the packed catalog process lock throughout;
/// this function never changes catalog authority.
///
/// `manifest` is the authenticated manifest of `retained`, as
/// [`validate_content_generation`] returned it.
fn retire_repacked_content(
    catalog: &mut PackedCatalog,
    loose: &LooseDirectories,
    retained: PhysicalContentGeneration,
    manifest: Option<&ContentGenerationManifest>,
) -> Result<(), RepackError> {
    let Some(manifest) = manifest else {
        return retire_stale_generations(catalog, &loose.root, selected_number(retained));
    };
    if manifest.generation != retained.generation {
        return Err(RepackError::Corrupt(
            "retained content manifest names another generation".into(),
        ));
    }

    // A post-repack writer may add content after this manifest was staged. Only
    // IDs covered by this immutable manifest can lose their loose fallback. The
    // catalog records which loose content files exist, so this looks only at those
    // (the manifest's entries are sorted by ID); directory syncs are batched by
    // the fixed two-hex-digit loose-content shard rather than performed per file.
    let covered = catalog
        .loose_ids(LooseKind::Content)
        .map_err(repack_catalog_error)?
        .into_iter()
        .filter(|id| {
            manifest
                .entries
                .binary_search_by_key(&ContentId::from_digest(*id), |entry| entry.id)
                .is_ok()
        })
        .collect::<Vec<_>>();
    if !covered.is_empty() {
        catalog
            .ensure_recovery_authority()
            .map_err(repack_catalog_error)?;
    }
    let mut retirement = catalog
        .track_loose_retirement()
        .map_err(repack_catalog_error)?;
    let recorded = catalog
        .intend_loose_removals(LooseKind::Content, &covered, &mut retirement)
        .map_err(repack_catalog_error)?;
    let barrier = catalog.loose_namespace_barrier("store.packed-loose-content.retire")?;
    loose.retire(LooseKind::Content, &recorded, None, barrier.as_ref())?;
    finish_loose_retirement(barrier, &recorded)?;
    settle_removed_loose(catalog, LooseKind::Content, &recorded).map_err(repack_catalog_error)?;
    retirement.finish();

    retire_stale_generations(catalog, &loose.root, selected_number(retained))
}

fn retire_stale_generations(
    catalog: &mut PackedCatalog,
    root: &PrivateDirectory,
    retained: Option<u64>,
) -> Result<(), RepackError> {
    let Some(parent) = generation_parent(root)? else {
        return Ok(());
    };
    for index in generation_index_names(&parent, |named| Some(named) != retained)? {
        let (generation, digest) = parse_index_file_name(&index).expect("classified index");
        remove_indexed_generation(&parent, OsStr::new(&index), generation, digest, &mut || {
            catalog
                .ensure_recovery_authority()
                .map_err(repack_catalog_error)
        })?;
    }
    Ok(())
}

/// What the repack report needs from one content generation, so the
/// generation's manifest need not be kept for it.
#[derive(Clone, Copy, Debug, Default)]
struct ContentGenerationStats {
    full: u64,
    delta: u64,
    max_depth: u8,
    bytes: u64,
}

impl ContentGenerationStats {
    fn of(manifest: Option<&ContentGenerationManifest>) -> Result<Self, RepackError> {
        let mut stats = Self::default();
        for entry in manifest.map_or(&[][..], |manifest| &manifest.entries) {
            if entry.delta_base.is_some() {
                stats.delta += 1;
            } else {
                stats.full += 1;
            }
            stats.max_depth = stats.max_depth.max(entry.delta_depth);
            stats.bytes = stats
                .bytes
                .checked_add(entry.physical_length)
                .ok_or_else(|| RepackError::Corrupt("content byte count overflow".into()))?;
        }
        Ok(stats)
    }
}

pub(super) fn object_catalog_error(error: CatalogError) -> ObjectStoreError {
    match error {
        CatalogError::Io(error) => ObjectStoreError::Io(error),
        CatalogError::Database(error) => ObjectStoreError::Backend(error.to_string()),
        error => ObjectStoreError::Integrity(error.to_string()),
    }
}
fn content_catalog_error(id: ContentId, error: CatalogError) -> ContentStoreError {
    match error {
        CatalogError::Io(error) => ContentStoreError::Io(error),
        CatalogError::Database(error) => ContentStoreError::Io(io::Error::other(error.to_string())),
        error => ContentStoreError::InvalidFormat {
            id,
            reason: error.to_string(),
        },
    }
}

/// Writers for the objects of a publication too large for a segment.
const LOOSE_WRITE_CONCURRENCY: usize = 8;

impl StoredInventory for PackedObjectStore {
    /// The records of every segment and the loose objects. The catalog is held for
    /// one segment at a time, not for the listing; a repack between two segments
    /// fails the listing, which can be run again.
    fn for_each_record(&self, visit: &mut dyn FnMut(StoredRecord)) -> Result<(), ObjectStoreError> {
        let (segments, active) = {
            let mut catalog = self.catalog()?;
            let segments = catalog.sealed_segment_ids().map_err(object_catalog_error)?;
            (segments, catalog.active_records())
        };
        for record in active {
            if let Some(record) = Self::stored_record(record)? {
                visit(record);
            }
        }
        for segment in segments {
            let records = self.catalog()?.sealed_records(segment).ok_or_else(|| {
                ObjectStoreError::Backend(
                    "the store was repacked while its records were listed; list them again".into(),
                )
            })?;
            for record in records {
                if let Some(record) = Self::stored_record(record)? {
                    visit(record);
                }
            }
        }
        for record in self
            .loose_metadata_inventory()
            .map_err(|error| ObjectStoreError::Backend(error.to_string()))?
        {
            let kind = ObjectKind::from_code(record.kind).ok_or_else(|| {
                ObjectStoreError::Integrity(format!(
                    "a loose object has unknown kind {}",
                    record.kind
                ))
            })?;
            visit(StoredRecord::Object {
                id: ObjectId::from_digest(record.digest),
                kind,
                bytes: record.logical_length,
            });
        }
        Ok(())
    }
}

#[async_trait]
impl RepositoryStore for PackedObjectStore {
    fn structural_inventory(&self) -> Option<&dyn StoredInventory> {
        Some(self)
    }

    fn collectable_structure(&self) -> Option<&dyn crate::CollectableStructure> {
        Some(self)
    }

    fn content_store(&self) -> ContentStore {
        PackedObjectStore::content_store(self)
    }

    /// One catalog append for every object and content blob that fits a segment.
    /// Delta-encoded content and anything larger is stored loose first.
    async fn put_publication(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        content: &[ContentItem<'_>],
    ) -> Result<StoredWrite, RepositoryStoreError> {
        // This adapter can report a fully deduplicated write without calling
        // the append or loose paths. Do not bypass recorded backpressure.
        #[cfg(target_os = "macos")]
        self.catalog()?
            .prepare_write()
            .map_err(object_catalog_error)?;
        let (mut records, loose_objects) = self
            .object_records(objects, LOOSE_WRITE_CONCURRENCY)
            .await?;
        let content_store = PackedObjectStore::content_store(self);
        let mut whole = Vec::with_capacity(content.len());
        let mut deltas = Vec::new();
        for item in content {
            if let Some(base) = item.base {
                if content_store.can_reuse_for_write(item.id())? {
                    continue;
                }
                // As in `ContentStore::put_many_with_bases`, a failed delta stores
                // the content whole.
                if let Ok(Some(envelope)) =
                    content_store.delta_envelope(item.id(), item.bytes(), base)
                {
                    deltas.push((item.id(), envelope));
                    continue;
                }
            }
            whole.push(item.content);
        }
        let loose_deltas = self.engine.put_loose_envelopes(&deltas)?;
        let (content_records, loose_content) =
            self.engine.content_records(whole.iter().copied())?;
        records.extend(content_records);
        let added = if records.is_empty() {
            Vec::new()
        } else {
            self.engine
                .catalog
                .put_records(&records)
                .map_err(object_catalog_error)?
        };
        let mut write = StoredWrite {
            objects: loose_objects
                .into_iter()
                .map(|(id, bytes)| (ObjectId::from_digest(id), bytes))
                .collect(),
            content: loose_deltas
                .into_iter()
                .chain(loose_content)
                .map(|(id, bytes)| (ContentId::from_digest(id), bytes))
                .collect(),
        };
        for record in added {
            if record.namespace == CONTENT_NAMESPACE {
                write
                    .content
                    .push((ContentId::from_digest(record.digest), record.stored_length));
            } else {
                write
                    .objects
                    .push((ObjectId::from_digest(record.digest), record.stored_length));
            }
        }
        Ok(write)
    }
}

#[async_trait]
impl ImmutableObjectStore for PackedObjectStore {
    fn structural_publication_store(&self) -> Option<&dyn crate::StructuralPublicationStore> {
        self.engine.settled().is_some().then_some(self)
    }

    async fn put_if_absent(&self, id: ObjectId, bytes: &[u8]) -> Result<(), ObjectStoreError> {
        self.put_batch(&[(id, bytes.to_vec())], 1).await
    }

    async fn put_batch(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ObjectStoreError> {
        let (records, _) = self.object_records(objects, concurrency).await?;
        if !records.is_empty() {
            self.engine
                .catalog
                .put_records(&records)
                .map_err(object_catalog_error)?;
        }
        Ok(())
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        let Some(payload) = self
            .engine
            .catalog
            .get(METADATA_NAMESPACE, *id.as_bytes())
            .map_err(object_catalog_error)?
        else {
            // Oversized metadata bypasses packed segments. Probe the loose
            // fallback only after the in-memory locator says the ID is not packed;
            // the common packed path must not issue one failed filesystem lookup
            // per logical object read.
            let object = self.engine.objects.get(id).await?;
            if let Some(trace) = &self.engine.trace {
                trace.object_get(object.kind as u8, object.canonical_bytes.len());
            }
            return Ok(object);
        };
        // SegmentReader authenticated the immutable segment and verified this
        // payload against the requested object digest before returning it.
        let kind = ObjectKind::from_code(payload.kind()).ok_or_else(|| {
            ObjectStoreError::Integrity("packed metadata has an unknown object kind".into())
        })?;
        if let Some(trace) = &self.engine.trace {
            trace.object_get(kind as u8, payload.bytes().len());
        }
        Ok(StoredObject {
            id,
            kind,
            canonical_bytes: payload.into_bytes().into(),
        })
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        let mut result = Vec::with_capacity(ids.len());
        for id in ids {
            result.push(match self.get(*id).await {
                Ok(_) => true,
                Err(ObjectStoreError::Missing(_)) => false,
                Err(e) => return Err(e),
            });
        }
        Ok(result)
    }
}

#[async_trait]
impl ContentReadBackend for PackedEngine {
    fn get_stored(&self, id: ContentId) -> Result<StoredContent, ContentStoreError> {
        let stored = self.read_stored(id)?;
        if let Some(trace) = &self.trace {
            trace.content_get(stored.stored_length());
        }
        Ok(stored)
    }

    /// Answers from indexed metadata in the same order reads resolve content: the
    /// published content generation's manifest, the segment index, then a loose
    /// envelope's header. No payload is read.
    fn logical_length(&self, id: ContentId) -> Result<u64, ContentStoreError> {
        if let Some(length) = self.with_generation(id, |reader| reader.logical_length(id))? {
            return Ok(length);
        }
        let length = self
            .catalog
            .logical_length(CONTENT_NAMESPACE, *id.as_bytes())
            .map_err(|error| content_catalog_error(id, error))?;
        match length {
            Some(length) => Ok(length),
            None => self.content.read_local_logical_length(id),
        }
    }
}

impl ContentWriteBackend for PackedEngine {
    fn put_many(&self, contents: &[VerifiedContent<&[u8]>]) -> Result<(), ContentStoreError> {
        let (records, _) = self.content_records(contents.iter().copied())?;
        if let Some(first) = records.first() {
            self.catalog.put_records(&records).map_err(|error| {
                content_catalog_error(ContentId::from_digest(first.digest), error)
            })?;
        }
        Ok(())
    }

    fn can_reuse_unpublished(&self, id: ContentId) -> Result<bool, ContentStoreError> {
        self.prove_content(id)
    }

    fn settled(&self) -> Result<Box<dyn SettledContentBackend + '_>, ContentStoreError> {
        match PackedEngine::settled(self) {
            Some(settled) => Ok(Box::new(settled)),
            None => Err(crate::content_store::deferred_backend_authority_error()),
        }
    }

    fn get_checked_stored_for_write(
        &self,
        id: ContentId,
        epoch: &CheckedContentEpoch,
    ) -> Result<StoredContent, ContentStoreError> {
        self.checked_content(id, epoch)
    }

    fn put_raw_envelopes(
        &self,
        envelopes: &[(ContentId, Vec<u8>)],
    ) -> Result<(), ContentStoreError> {
        // Delta envelopes are stored in the loose content directory. Reads resolve
        // delta chains through get_stored, which checks both the packed catalog
        // and loose files, so a delta whose base lives in a packed segment
        // resolves correctly.
        self.put_loose_envelopes(envelopes).map(drop)
    }

    fn supports_raw_envelopes(&self) -> bool {
        true
    }
}

impl SettledContentBackend for SettledEngine<'_> {
    fn get_checked_stored(
        &self,
        id: ContentId,
        epoch: &CheckedContentEpoch,
    ) -> Result<StoredContent, ContentStoreError> {
        self.engine.checked_content(id, epoch)
    }

    fn qualify_block(
        &self,
        ids: &[ContentId],
        authenticate: bool,
        proven: &mut HashSet<ContentId>,
    ) -> Result<(), ContentStoreError> {
        if authenticate {
            self.verify_content_block(ids, proven)
        } else {
            self.prove_present_block(ids, proven, &CheckedContentEpoch::default())
        }
    }

    fn prove_present_block(
        &self,
        ids: &[ContentId],
        proven: &mut HashSet<ContentId>,
        epoch: &CheckedContentEpoch,
    ) -> Result<(), ContentStoreError> {
        let Some(&first) = ids.first() else {
            return Ok(());
        };
        // One admission per bounded block; no diagnostic leaf lookups and no
        // per-ID growth of the mutex scope or enumeration of the ledger.
        // A window interrupted to load cold metadata resumes through `proven`.
        self.engine.admit_content(first, |catalog| {
            catalog.prepare_write()?;
            checked_content::bind_generation(epoch, catalog.content_generation())?;
            for &id in ids {
                if !proven.contains(&id) && self.engine.prove_catalog_content(catalog, id)? {
                    proven.insert(id);
                }
            }
            Ok(())
        })
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "store_publication_tests.rs"]
mod publication_tests;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "publication_route_tests.rs"]
mod publication_route_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "store_bootstrap_entry_tests.rs"]
mod store_bootstrap_entry_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn traced_deferred_store_counts_storage_work_without_extending_its_lifetime() {
        let root = tempfile::tempdir().unwrap();
        let (store, trace) = PackedObjectStore::open_deferred_traced(root.path()).unwrap();
        let bytes = wheat_core::DirectoryNode::default().canonical_bytes();
        let id = ObjectId::of_canonical_bytes(&bytes);
        store.put_if_absent(id, &bytes).await.unwrap();
        store.get(id).await.unwrap();

        let snapshot = trace.snapshot().unwrap();
        assert_eq!(snapshot.object_put_attempts, 1);
        assert_eq!(snapshot.object_gets, 1);
        assert!(snapshot.catalog_gets >= 2);
        assert_eq!(snapshot.deferred_appends, 1);
        assert_eq!(snapshot.deferred_index_transactions, 1);
        assert_eq!(snapshot.locator_recounts, 0);

        let final_snapshot = store.close_with_trace().unwrap().unwrap();
        assert_eq!(final_snapshot.object_put_attempts, 1);
        assert_eq!(final_snapshot.bulk_finalizations, 1);
        assert_eq!(final_snapshot.locator_recounts, 0);
        assert!(trace.snapshot().is_none());
    }

    #[test]
    fn delta_across_packed_and_loose_resolves_through_chain() {
        let root = tempfile::tempdir().unwrap();
        let store = PackedObjectStore::open_deferred(root.path()).unwrap();
        let content = store.content_store();

        // Base content stored raw → goes to packed segment via put_many backend.
        let base = b"hello world this is the base content for delta testing purposes here";
        let base_id = content.put(base).unwrap();
        assert_eq!(content.get(base_id).unwrap(), base);

        // Build a chain up to depth 14 (one below MAX_DELTA_CHAIN_DEPTH).
        let mut prev_id = base_id;
        let mut versions: Vec<(wheat_core::ContentId, Vec<u8>)> = Vec::new();
        for i in 1..=14 {
            let data = format!(
                "hello world this is version {i:03} content for delta testing purposes here"
            );
            let data = data.into_bytes();
            let id = wheat_core::ContentId::of(&data);
            content
                .put_with_base(VerifiedContent::new(data.as_slice()), prev_id)
                .unwrap();
            let read_back = content.get(id).unwrap();
            assert_eq!(read_back, data, "depth-{i} delta read failed");
            versions.push((id, data));
            prev_id = id;
        }

        // Verify all versions are still readable.
        for (i, (id, expected)) in versions.iter().enumerate() {
            let read_back = content.get(*id).unwrap();
            assert_eq!(&read_back, expected, "re-read of depth-{} failed", i + 1);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn selected_generation_verifies_the_directory_that_will_become_authority() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("content-generations");
        let generation = parent.join("1");
        fs::create_dir_all(&generation).unwrap();
        let index = ContentGenerationManifest::new(1, Vec::new())
            .unwrap()
            .index()
            .unwrap()
            .encoded()
            .unwrap();
        let authority = PhysicalContentGeneration {
            generation: 1,
            manifest: *blake3::hash(&index).as_bytes(),
        };
        fs::write(
            content_generation_index_path(&parent, 1, &authority.manifest),
            index,
        )
        .unwrap();
        let root = PrivateDirectory::open(temp.path(), false).unwrap();
        let selected = SelectedContentGeneration::open(&root, authority)
            .unwrap()
            .unwrap();
        selected.verify_namespace(&root).unwrap();
        fs::rename(&generation, parent.join("displaced")).unwrap();
        fs::create_dir(&generation).unwrap();
        assert!(selected.verify_namespace(&root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn generation_check_replaces_interrupted_marker_without_writing_its_referent() {
        let root = tempfile::tempdir().unwrap();
        let path = content_generation_check_path(root.path());
        let directory = path.parent().unwrap();
        fs::create_dir(directory).unwrap();
        let outside = root.path().join("outside");
        fs::write(&outside, b"keep").unwrap();
        let partial = directory.join(super::super::files::CONTENT_GENERATION_CHECK_PARTIAL);
        std::os::unix::fs::symlink(&outside, &partial).unwrap();
        let check = ContentGenerationCheck {
            generation: super::super::catalog::no_content_generation(),
            files: Vec::new(),
        };
        record_content_generation_check(&PrivateDirectory::open(directory, false).unwrap(), &check)
            .unwrap();
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
        assert!(!partial.exists());
        assert_eq!(
            fs::read(&path).unwrap(),
            wheat_core::encode_content_generation_check(&check).unwrap()
        );
    }

    #[test]
    fn open_settles_loose_files_a_crash_left_pending() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("storage");
        let store = PackedObjectStore::create(&storage).unwrap();
        let written = [1_u8; 32];
        let never_written = [2_u8; 32];
        let (admission, recorded) = store
            .engine
            .intend_loose_writes(LooseKind::Object, &[written, never_written])
            .unwrap();
        assert_eq!(recorded, [written, never_written]);
        let path = store.engine.loose.path(LooseKind::Object, &written);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"twelve bytes").unwrap();
        let temporary = path.with_file_name(format!(".{}.4242.0.tmp", hex::encode(written)));
        fs::write(&temporary, b"partial").unwrap();
        // The process stops here, before settling either file.
        drop(admission);
        drop(store);

        let reopened = PackedObjectStore::open(&storage).unwrap();
        assert_eq!(reopened.stored_bytes().unwrap().loose_objects, 12);
        assert!(!temporary.exists());
        let catalog = reopened.catalog().unwrap();
        assert_eq!(catalog.loose_ids(LooseKind::Object).unwrap(), [written]);
        assert!(catalog.pending_loose().unwrap().is_empty());
    }

    #[tokio::test]
    async fn open_retries_interrupted_post_head_content_retirement() {
        let directory = tempfile::tempdir().unwrap();
        let storage = directory.path().join("storage");
        let objects = PackedObjectStore::create(&storage).unwrap();
        let content = objects.content_store();
        let heads = LocalPublicationStore::new(directory.path().join("repository.head"));
        let bytes = vec![b'c'; 256 * 1024];
        let id = content.put(&bytes).unwrap();
        let loose_path = content.path(id);
        crate::RepositoryPublisher::new(&objects, &content, &heads)
            .initialize(&wheat_core::Repository::new(wheat_core::Tree::new()))
            .await
            .unwrap();
        let plan = objects
            .plan_repack(&heads, RepackOptions::default())
            .await
            .unwrap();
        objects.execute_repack(&heads, plan).unwrap();
        assert!(!loose_path.exists());
        // An interrupted retirement leaves the file in place and its row pending,
        // which is what this recreates, without touching catalog authority.
        objects
            .engine
            .intend_loose_writes(LooseKind::Content, &[*id.as_bytes()])
            .unwrap();
        fs::create_dir_all(loose_path.parent().unwrap()).unwrap();
        fs::write(&loose_path, b"redundant interrupted cleanup debris").unwrap();
        drop(content);
        drop(objects);

        for _ in 0..2 {
            let reopened = PackedObjectStore::open(&storage).unwrap();
            assert_eq!(reopened.content_store().get(id).unwrap(), bytes);
            assert!(!loose_path.exists());
            assert_eq!(reopened.stored_bytes().unwrap().loose_content, 0);
            assert!(
                reopened
                    .catalog()
                    .unwrap()
                    .pending_loose()
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn unpublished_first_repack_is_reclaimed_on_open_and_same_plan_retry() {
        for reopen in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let storage = root.path().join("storage");
            let mut store = PackedObjectStore::create(&storage).unwrap();
            let heads = LocalPublicationStore::new(root.path().join("repository.head"));
            let content = store.content_store();
            let bytes = vec![b'c'; 256 * 1024];
            let id = content.put(&bytes).unwrap();
            crate::RepositoryPublisher::new(&store, &content, &heads)
                .initialize(&wheat_core::Repository::new(wheat_core::Tree::new()))
                .await
                .unwrap();
            drop(content);
            let plan = store
                .plan_repack(&heads, RepackOptions::default())
                .await
                .unwrap();
            let ContentRepackPlan::Replace(analysis) = plan.prepared_content else {
                panic!("first repack must stage content");
            };
            let staged = prepare_content_repack(&store.content_store(), analysis).unwrap();
            let installed = stage_content_generation(&store.engine.loose.root, &staged).unwrap();
            let indexes = storage.join("content-generations");
            let index =
                content_generation_index_path(&indexes, installed.generation, &installed.manifest);
            assert!(index.is_file());
            if reopen {
                drop(store);
                store = PackedObjectStore::open(&storage).unwrap();
                assert!(!index.exists());
                assert!(!indexes.join(installed.generation.to_string()).exists());
            }
            let repeated = stage_content_generation(&store.engine.loose.root, &staged).unwrap();
            assert_eq!(repeated, installed);
            assert_eq!(store.content_store().get(id).unwrap(), bytes);
        }
    }

    #[test]
    fn partial_generation_cleanup_recovers_after_invalid_indexes_are_durable() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("content-generations");
        let child = parent.join("2");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("shard-000000.pack"), b"partial").unwrap();
        let invalid = parent.join(format!("2-{}.manifest", "0".repeat(64)));
        fs::write(&invalid, b"incomplete index").unwrap();
        let held = PrivateDirectory::open(root.path(), false).unwrap();
        GENERATION_CLEANUP_CUT.with(|cut| cut.set(Some("partial-indexes-durable")));
        assert!(
            remove_partial_generations(&held, Some(1), &mut (), |_| Ok(()), |_| Ok(())).is_err()
        );
        GENERATION_CLEANUP_CUT.with(|cut| cut.set(None));
        assert!(!invalid.exists());
        assert!(child.is_dir());
        for _ in 0..2 {
            remove_partial_generations(&held, Some(1), &mut (), |_| Ok(()), |_| Ok(())).unwrap();
            assert!(!child.exists());
        }
    }

    #[test]
    fn indexed_generation_cleanup_recovers_after_numeric_child_is_durable() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("2");
        fs::create_dir(&child).unwrap();
        // A previous interruption may already have removed all of the shards.
        let index = ContentGenerationManifest::new(2, Vec::new())
            .unwrap()
            .index()
            .unwrap()
            .encoded()
            .unwrap();
        let digest = hex::encode(blake3::hash(&index).as_bytes());
        let leaf = format!("2-{digest}.manifest");
        let path = root.path().join(&leaf);
        fs::write(&path, index).unwrap();
        let parent = PrivateDirectory::open(root.path(), false).unwrap();
        GENERATION_CLEANUP_CUT.with(|cut| cut.set(Some("indexed-child-durable")));
        assert!(
            remove_indexed_generation(&parent, OsStr::new(&leaf), 2, &digest, &mut || Ok(()))
                .is_err()
        );
        GENERATION_CLEANUP_CUT.with(|cut| cut.set(None));
        assert!(path.is_file());
        assert!(!child.exists());
        for _ in 0..2 {
            remove_indexed_generation(&parent, OsStr::new(&leaf), 2, &digest, &mut || Ok(()))
                .unwrap();
            assert!(!path.exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn partial_generation_cleanup_ignores_linked_index_without_reading_its_target() {
        let root = tempfile::tempdir().unwrap();
        let generations = root.path().join("content-generations");
        let partial = generations.join("2");
        fs::create_dir_all(&partial).unwrap();
        fs::write(partial.join("shard-000000.pack"), b"partial").unwrap();
        let name = format!("2-{}.manifest", "0".repeat(64));
        let unrelated = root.path().join("unrelated");
        std::os::unix::fs::symlink(&unrelated, generations.join(&name)).unwrap();

        for _ in 0..2 {
            remove_partial_generations(
                &PrivateDirectory::open(root.path(), false).unwrap(),
                Some(1),
                &mut (),
                |_| Ok(()),
                |_| Ok(()),
            )
            .unwrap();
            assert!(!partial.exists());
            assert!(generations.join(&name).is_symlink());
            assert!(!unrelated.exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retired_recovery_refuses_a_symlink_root_without_touching_it() {
        let outside = tempfile::tempdir().unwrap();
        let marker = outside.path().join("outside");
        fs::write(&marker, b"keep").unwrap();
        let root = tempfile::tempdir().unwrap();
        let retired = root.path().join(sweep::RETIRED_DIRECTORY);
        std::os::unix::fs::symlink(outside.path(), &retired).unwrap();
        for _ in 0..2 {
            assert!(
                sweep::remove_retired(&PrivateDirectory::open(root.path(), false).unwrap())
                    .is_err()
            );
            assert!(retired.is_symlink());
            assert_eq!(fs::read(&marker).unwrap(), b"keep");
        }
    }

    #[test]
    fn deferred_close_failure_is_returned_by_packed_store() {
        let root = tempfile::tempdir().unwrap();
        let store = PackedObjectStore::open_deferred(root.path()).unwrap();
        store.test_fail_close_before_finalize().unwrap();
        let error = store.close().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("test failure before deferred bulk finalization")
        );
        PackedObjectStore::open_deferred(root.path())
            .unwrap()
            .close()
            .unwrap();
    }
}
