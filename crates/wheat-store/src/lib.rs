//! Local content-addressed storage for the Wheat prototype.
//!
//! Repository model identities remain in `wheat-core`; this crate owns only
//! byte retention and integrity verification for those identities.

mod application_map;
mod batch;
mod change_map;
mod chunker;
pub use chunker::ContentChunker;
mod commit_content;
mod commit_writer;
mod content_arrivals;
mod content_batch;
mod content_closure;
mod content_manifest;
mod content_presence;
pub use content_batch::ContentWriteBatch;
pub use content_presence::{ContentObservation, ContentPresenceBatch, ContentPresenceProof};
mod content_generation;
pub use content_generation::{
    CONTENT_GENERATION_SHARD_ENTRIES, ContentGenerationEntry, ContentGenerationIndex,
    ContentGenerationManifest, ContentGenerationShardRef, content_generation_index_path,
    content_generation_shard_manifest_path, content_generation_shard_pack_path,
    read_content_generation, read_content_generation_index,
};
mod content_map;
mod history_map;
pub use history_map::{HistoryMapCursor, HistoryMapDelta, HistoryMapError, HistoryMapStore};
mod content_repack;
pub use content_repack::{
    ContentGenerationTarget, ContentHistoryPair, ContentRepackAnalysis, ContentRepackError,
    ContentRepackInput, ContentRepackLimits, ContentRepackPlan, GenerationQualifiedEnvelope,
    PreparedContentGeneration, plan_content_repack, prepare_content_repack, publish_content_repack,
};
mod codec;
pub use codec::HARD_LOGICAL_RECORD_BYTES;
mod content_io;
mod delta;
mod directory_chunks;
mod directory_fs;
mod disposable_index;
mod durability;
mod frontier_index;
mod publication_barrier;
#[doc(hidden)]
pub mod publication_fault;
mod publication_record;
#[cfg(target_os = "macos")]
pub mod strict_sqlite;
pub use frontier_index::{FrontierIndex, FrontierIndexError};
mod conflict_index;
mod path_history_index;
pub use conflict_index::{ConflictIndex, ConflictIndexError, IndexedConflict, IndexedConflicts};
pub use path_history_index::{PathHistoryIndex, PathHistoryIndexError, PathTouch, PathTouches};
mod increment_validation;
pub use increment_validation::{Arrival, IncrementBudget, IncrementReport};
mod label_move;
pub use label_move::{BackwardLabel, NotForward};
mod loose;
mod merkle_tree;
mod metadata_repack;
mod mutation_publication;
mod object_graph;
mod object_store_adapter;
mod ownership;
pub use ownership::{
    LivenessProof, Owner, OwnerId, OwnerKind, OwnershipError, OwnershipLimits, OwnershipManifest,
    OwnershipManifestId, prove_union_liveness, prove_union_liveness_bounded,
    prove_union_liveness_with,
};
mod packed;
mod provenance;
pub use packed::{
    PackedObjectStore, PackedStoreTrace, PackedStoreTraceSnapshot, RepackError, RepackOptions,
    RepackPlan, RepackReport, StoredBytes,
};
mod remote_packed;
pub use remote_packed::{RemotePackedStore, RemotePackedStoreConfig};
mod blame;
pub use blame::{Blame, BlameChange, BlameError, BlameLimits, BlameOrigin, BlameRange, blame};
mod browse;
mod state_scan;
pub use state_scan::{
    EditOrigin, StateEdit, StateEditCursor, StateEditPage, StateTree, StateTreeCursor,
    StateTreePage, TreeOrigin,
};
mod network_bundle;
mod network_import;
mod private_stage_head;
mod publication;
mod radix;
mod repositories_directory;
mod repository_directory;
pub use browse::{
    BrowseError, BrowsedFile, HistoryItem, HistoryPage, RepositoryBrowser, TimeHistoryPage,
};
mod browse_conflicts;
pub use browse_conflicts::{
    ConflictDetail, ConflictEditItem, ConflictEditOutcome, ConflictItem, ConflictPage,
    ConflictPageLimits, ConflictPath, ConflictPathEdit,
};
mod repository_envelope;
mod repository_hydration;
mod repository_integration;
pub use repository_integration::IntegrationOutcome;
mod repository_mutation;
mod repository_projected_commits;
mod repository_publication;
mod repository_rebase;
pub use repository_rebase::RebaseOutcome;
mod repository_reader;
mod repository_store;
pub use repository_store::{
    NetworkStore, PendingPublications, PendingView, ReceivedBytes, RepositoryStage,
    RepositoryStore, RepositoryStoreError, SeparateRepositoryStore, StagedPublication, StoredWrite,
    put_separately,
};
mod repository_rewrite;
mod repository_transition;
mod repository_union;
pub use repository_union::{
    EnvelopeUnion, LabelChange, LabelMerge, LabelPolicy, RepositoryUnionError, merge_labels,
};
mod repository_verify;
pub use repository_verify::{RepositoryValidationPhase, TransitionValidationOptions};
mod verification_scratch;
pub use repository_reader::RepositoryReader;
mod revision_map;
mod revision_merge;
pub use revision_merge::{MergeBudget, MergeWork};
mod semantic_checks;
mod sets;
mod snapshot;
mod structure_gc;
pub use snapshot::{
    ContentBatch, InventoryEntry, MemorySnapshotSink, NativeSnapshot, ObjectBatch, SnapshotError,
    SnapshotId, SnapshotLimits, SnapshotManifest, SnapshotSink, SnapshotSource, export_snapshot,
    export_snapshot_to, read_snapshot_manifest, restore_snapshot, restore_snapshot_from,
    stage_snapshot_from,
};
pub use structure_gc::{
    CollectableStructure, Counts, ObjectMarks, PinnedObjects, PoolHeads, StorePin, StoredInventory,
    StoredRecord, StructureCollection, StructureCollectionError, StructureReport, SweepReport,
    ValidatedHeads, analyze_structure, collect_structure, validate_heads,
};
mod structural_admission;
mod structural_delta;
pub use structural_admission::{StructuralAdmission, StructuralPublicationStore};
pub use structural_delta::{
    DeltaStep, StructuralDelta, StructuralDeltaError, StructuralDeltaLimits, StructuralDeltaStats,
};
mod view_lineage;

pub use application_map::{
    ApplicationMapCursor, ApplicationMapDelta, ApplicationMapDeltaLimits, ApplicationMapError,
    ApplicationMapStore,
};
pub use batch::BatchObjectStore;
pub use change_map::{
    ChangeMapCursor, ChangeMapDelta, ChangeMapDeltaLimits, ChangeMapError, ChangeMapStore,
};
pub use commit_writer::{
    CommitContentSource, CommitWriterError, PersistedCommit, PersistedCommitWriter,
    PrivateStageCommitContent,
};
pub use content_map::{
    ContentMapCursor, ContentMapDelta, ContentMapDeltaLimits, ContentMapError, ContentMapStore,
};
pub use directory_fs::{PrivateDirectory, open_private_lock_file, remove_staged_directory};
#[cfg(target_os = "linux")]
pub use durability::sync_filesystem;
pub use durability::{
    Durability, sync_directory, sync_directory_handle, sync_staged_checkout, sync_staged_directory,
};
pub use loose::{
    ImmutableObjectStore, LooseObjectStore, ObjectKind, ObjectStoreError, StoredObject,
};
pub use merkle_tree::{
    ChunkWalk, DirectoryPage, FinalTreeUpdateLimits, MerkleTreeError, MerkleTreeStore,
    StoredDirectory, TreeContentCursor, TreeContentWalkLimits, TreeDiff, TreeDiffCursor,
    TreeDiffLimits, TreeEdit, TreeFile, TreeListing, TreePathFilter, TreePathLimits,
    TreePathSelection, TreePathShape, TreeSelectionLimits, TreeWalkLimits, WalkedChunk,
};
pub use mutation_publication::{
    LabelMove, PreparedMutationPublication, finalize_mutation_publication,
    prepare_mutation_publication, prepare_mutation_publication_moving_label,
};
pub use network_bundle::{
    BundleError, ExportLimits, StructureExport, bundle_content_directory,
    bundle_structure_directory, read_bundle_content_chunk, read_bundle_manifest,
};
pub use network_import::{ImportError, ImportLimits, ImportedNetwork};
pub use object_store_adapter::{
    ObjectStoreAdapter, ObjectStoreAdapterBuildError, S3ObjectStoreConfig,
};
pub use private_stage_head::PrivateStageHead;
pub use provenance::{LaterEdits, PathHistory, PathStep};
pub use publication::{
    LocalPublicationStore, PUBLISH_RECEIPT_RETENTION_SECONDS, PublicationError, PublicationStore,
    RepositoryHead,
};
pub use publication_barrier::{DurablePublication, PublicationBarrier};
pub use repositories_directory::{
    NetworkDirectory, PlacedRepository, RepositoriesDirectory, RepositoriesDirectoryError,
};
pub use repository_directory::{
    PendingRepository, RepositoryDirectory, RepositoryDirectoryError, RepositoryFile,
};
pub use repository_envelope::PreparedInitialHead;
pub use repository_mutation::{
    AuthoringSession, CompositionProgress, PROGRESS_EVERY_CHANGES, PROGRESS_INTERVAL,
    PersistedConflictResolution, PersistedRepositoryMutator, PreparedRepositoryMutation,
    RepositoryMutationError,
};
pub use repository_publication::{RepositoryPublicationError, RepositoryPublisher};
pub use repository_rewrite::{
    PreparedRepositoryRewrite, RepositoryRewriteError, RepositoryRewriter, RewriteMapping,
    SquashRewriteRequest, SquashStops, finalize_repository_rewrite,
};
pub use revision_map::{
    RevisionMapCursor, RevisionMapDelta, RevisionMapDeltaLimits, RevisionMapError, RevisionMapStore,
};
pub use sets::{
    ChangeSetCursor, ChangeSetStore, CollectionError, ConflictSetCursor, ConflictSetStore,
    ContentSetCursor, ContentSetDelta, ContentSetDeltaLimits, ContentSetStore,
    ProjectedCommitSetCursor, ProjectedCommitSetDelta, ProjectedCommitSetStore, RetainedSetCursor,
    RetainedSetDelta, RetainedSetDeltaLimits, RetainedSetStore,
};
pub use view_lineage::{
    ViewLineageError, ViewLineageLimits, ViewLineageMapStore, ViewLineageValidation,
};

mod content_blobs;
mod content_gc;
mod content_store;
mod content_stream;
pub use content_arrivals::{ManifestArrivalError, ManifestArrivals};
pub use content_blobs::{
    BlobPage, BlobRead, ContentBlobStore, RecordInfo, RecordReferences, record_info,
    record_logical_length,
};
pub use content_gc::{
    ContentInventory, ContentMarks, GcError, MarkCounts, SWEEP_PAGE_IDS, SweepCounts, sweep,
};
pub use content_store::{ContentItem, ContentStore, ContentStoreError};
pub use content_stream::{
    CheckedReader, ContentReader, ContentWriter, SealedContent, StreamExpectation,
};

/// Read-only segment and loose-object access for analysis tools (e.g.
/// `wheat store analyze`).
#[doc(hidden)]
pub mod packed_segment_reader {
    use std::fs::File;
    use std::path::Path;

    use wheat_core::SegmentIndexEntry;

    use crate::codec;
    use crate::packed::{active::ActiveSegment, segment::SegmentReader};

    /// Authenticated segment view returned by [`open_segment`] and
    /// [`open_active_segment`].
    pub struct AuthenticatedSegment {
        reader: Reader,
    }

    enum Reader {
        Sealed(SegmentReader),
        Active(ActiveSegment),
    }

    /// A single index entry exposed for measurement.
    pub struct SegmentEntry {
        pub namespace: u8,
        pub kind: u16,
        pub codec: u8,
        pub digest: [u8; 32],
        pub offset: u64,
        pub logical_length: u64,
        pub stored_length: u64,
        /// In-segment delta base, for metadata stored as a delta.
        pub delta_base: Option<[u8; 32]>,
        /// Links to the chain's whole record; 0 for whole entries.
        pub delta_depth: u8,
    }

    impl AuthenticatedSegment {
        /// Returns all authenticated index entries.
        pub fn entries(&self) -> Vec<SegmentEntry> {
            let entries: &[SegmentIndexEntry] = match &self.reader {
                Reader::Sealed(reader) => reader.authenticated_entries(),
                Reader::Active(active) => active.entries(),
            };
            entries
                .iter()
                .map(|e| SegmentEntry {
                    namespace: e.namespace,
                    kind: e.kind,
                    codec: e.codec,
                    digest: e.digest,
                    offset: e.offset,
                    logical_length: e.logical_length,
                    stored_length: e.stored_length,
                    delta_base: e.delta_base,
                    delta_depth: e.delta_depth,
                })
                .collect()
        }

        /// Reads and verifies one indexed payload, bounded before allocation.
        pub fn read_entry_bounded(
            &mut self,
            namespace: u8,
            digest: [u8; 32],
            max: usize,
        ) -> Result<Option<Vec<u8>>, String> {
            match &mut self.reader {
                Reader::Sealed(reader) => reader
                    .lookup_entry_bounded(namespace, digest, max)
                    .map(|found| found.map(|(_, payload)| payload.into_bytes()))
                    .map_err(|error| error.to_string()),
                Reader::Active(active) => active
                    .lookup_entry_bounded(namespace, digest, max)
                    .map(|found| found.map(|(_, payload)| payload.into_bytes()))
                    .map_err(|error| error.to_string()),
            }
        }

        /// Releases decompressed shared-block scratch during bounded traversals.
        pub fn clear_block_cache(&mut self) {
            if let Reader::Sealed(reader) = &mut self.reader {
                reader.clear_block_cache();
            }
        }
    }

    /// Opens and authenticates a sealed segment file.
    pub fn open_segment(file: File) -> Result<AuthenticatedSegment, String> {
        Ok(AuthenticatedSegment {
            reader: Reader::Sealed(SegmentReader::open(file).map_err(|e| e.to_string())?),
        })
    }

    /// Opens a packed store's active segment, a log of appends, read-only at
    /// its newest verified append.
    pub fn open_active_segment(path: &Path) -> Result<AuthenticatedSegment, String> {
        Ok(AuthenticatedSegment {
            reader: Reader::Active(ActiveSegment::open_read_only(path).map_err(|e| e.to_string())?),
        })
    }

    /// Read a loose envelope file and return the decompressed canonical bytes.
    ///
    /// This is the synchronous counterpart of `LooseObjectStore::get` exposed
    /// for analysis tools that need to identify object kinds without an async
    /// runtime.
    pub fn read_loose_envelope(path: &Path) -> Result<Vec<u8>, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let physical_length = file.metadata().map_err(|e| e.to_string())?.len();
        codec::read_envelope_file(&mut file, physical_length, codec::HARD_LOGICAL_RECORD_BYTES)
            .map_err(|e| format!("{e}"))
    }
}

/// Test helpers for integration tests that need to build segments directly.
#[doc(hidden)]
pub mod packed_segment_test_helpers {
    use wheat_core::{CanonicalObject, validate_canonical_object};

    use crate::packed::segment::{
        CheckedRecord, METADATA_NAMESPACE, SegmentBuilder, SegmentRecord, prepare_record,
    };

    /// Build a segment from canonical closure objects (with block compression)
    /// and return its serialized bytes.
    pub fn build_segment_bytes(objects: &[CanonicalObject]) -> Vec<u8> {
        use std::io::Read;
        let mut builder = SegmentBuilder::new(std::env::temp_dir()).unwrap();
        for object in objects {
            let kind = validate_canonical_object(&object.bytes).unwrap();
            let kind_code = wheat_core::SegmentIndexEntry::canonical_kind_code(kind);
            let record = SegmentRecord {
                namespace: METADATA_NAMESPACE,
                kind: kind_code,
                digest: *object.id.as_bytes(),
                bytes: &object.bytes,
            };
            builder
                .push_prepared(prepare_record(CheckedRecord::check(record).unwrap()).unwrap())
                .unwrap();
        }
        let sealed = builder.seal().unwrap();
        let mut file = sealed.file.reopen().unwrap();
        let mut result = Vec::new();
        file.read_to_end(&mut result).unwrap();
        result
    }
}
