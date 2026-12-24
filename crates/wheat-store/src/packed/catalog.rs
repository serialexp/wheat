//! Durable publication catalog for immutable and active packed segments.
//!
//! `catalog.head` and the newest verified frame of the active segment's log are
//! authority for packed entries: their SQLite rows can be rebuilt from the
//! authenticated immutable chain and active segment. The same database holds
//! authoritative pending loose-file intents, which cannot be rebuilt that way.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    ops::{Deref, DerefMut},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;
use tracing::debug_span;
use wheat_core::{
    PhysicalCatalogRef, PhysicalCatalogSnapshot, PhysicalContentGeneration,
    PhysicalSegmentDescriptor, RepackIntent, SegmentId, SegmentIndexEntry, SegmentRecordError,
    decode_physical_catalog_head, decode_physical_catalog_snapshot, decode_repack_intent,
    encode_physical_catalog_head, encode_physical_catalog_snapshot, encode_repack_intent,
};

use super::{
    active::{ActiveError, ActivePublishedState, ActiveSegment, ActiveWrite, ActiveWritten},
    bulk::{BulkSegment, FinalizedBulk},
    content_read::{SelectedSegmentContent, SelectedSegmentRecord},
    segment::{
        CheckedRecord, MAX_SEGMENT_PAYLOAD_BYTES, METADATA_NAMESPACE, PreparedSegmentRecord,
        SealedSegment, SegmentBuilder, SegmentError, SegmentReader, SegmentRecord, VerifiedPayload,
        claimed_object_count, prepare_delta_record, prepare_record, verify_payload,
    },
    settlement::SettledRoot,
    trace::PackedStoreTraceCounters,
};
#[cfg(test)]
use std::fs;

use crate::{Durability, directory_fs::PrivateDirectory};

#[cfg(all(test, target_os = "macos"))]
#[path = "catalog_strict_matrix_tests.rs"]
mod catalog_strict_matrix_tests;
#[path = "catalog_locator.rs"]
mod locator;
#[path = "loose_index.rs"]
mod loose_index;
#[cfg(all(test, target_os = "macos"))]
#[path = "catalog_open_recovery_tests.rs"]
mod open_recovery_tests;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "staged_locator.rs"]
pub(super) mod staged_locator;
#[cfg(all(test, target_os = "macos"))]
#[path = "catalog_strict_tests.rs"]
mod strict_tests;
use locator::open_stock_locator;
#[cfg(target_os = "macos")]
use locator::open_strict;
pub(super) use locator::{LocatorConnection, Synchronous};
pub(crate) use loose_index::LooseKind;
#[path = "collect.rs"]
mod collect;
pub(crate) use collect::{Keep, RetiredSegments, build_collection};

const SCHEMA: &str = include_str!("catalog_sql/schema.sql");
const LOOKUP: &str = include_str!("catalog_sql/lookup.sql");
const SCHEMA_VERSION: i64 = 7;
const SEGMENT_SUFFIX: &str = ".segment";
const CATALOG_SUFFIX: &str = ".catalog";
pub(super) const CATALOG_HEAD_FILE: &str = "catalog.head";
pub(super) const CATALOG_LOCK_FILE: &str = "catalog.lock";
/// The locator index, with its journal, WAL and shared-memory sidecars beside it.
pub(super) const LOCATOR_FILE: &str = "catalog-locator.sqlite3";
const LOCATOR_WAL_FILE: &str = "catalog-locator.sqlite3-wal";
/// A private copy with this marker must not be opened through ordinary recovery.
pub(super) const STAGED_LOCATOR_MARKER: &str = "catalog-locator.sqlite3.staged-rebuild";
const LOCATOR_FILES: [&str; 4] = [
    LOCATOR_FILE,
    "catalog-locator.sqlite3-journal",
    LOCATOR_WAL_FILE,
    "catalog-locator.sqlite3-shm",
];
pub(super) const SEGMENTS_DIRECTORY: &str = "segments";
pub(super) const CATALOGS_DIRECTORY: &str = "catalog";
pub(super) const ACTIVE_FILE: &str = "active.segment";
/// Present while a catalog is open, under its lock: an open that finds it knows the
/// last one did not end cleanly. It is never synced, so a power loss may take it
/// with it; a process that crashed or was killed leaves it.
pub(crate) const SESSION_FILE: &str = "catalog.session";
/// The fresh active segment `retire_active` builds before renaming it into place.
pub(super) const NEXT_ACTIVE_FILE: &str = "active.segment.next";
pub(super) const BULK_FILE_PREFIX: &str = "bulk-";
pub(super) const REPACK_INTENT_FILE: &str = "repack.intent";
// PhysicalCatalogSnapshotV1: fixed fields plus fixed-size V1 segment descriptors.
pub(super) const MAX_SNAPSHOT_BYTES: u64 =
    4 + 2 + 8 + 4 + wheat_core::MAX_PHYSICAL_CATALOG_SEGMENTS as u64 * (8 + 8 + 32 + 8) + 8 + 32;
pub(super) const DEFAULT_ACTIVE_TARGET_BYTES: u64 = super::active::ACTIVE_SEGMENT_TARGET_BYTES;

#[derive(Debug, Error)]
pub(crate) enum CatalogError {
    #[error("packed catalog is already open by another process")]
    Busy,
    #[error("catalog I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("catalog database failed: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("catalog record failed: {0}")]
    Record(#[from] SegmentRecordError),
    #[error("segment failed: {0}")]
    Segment(#[from] SegmentError),
    #[error("active segment failed: {0}")]
    Active(#[from] ActiveError),
    #[error("catalog chain is corrupt: {0}")]
    Corrupt(&'static str),
    #[error("catalog must be reopened after an interrupted seal")]
    Poisoned,
    /// A read beside an append found the locator in need of repair, which waits
    /// for the append. [`SharedCatalog`] retries the read once it is done.
    #[error("the locator needs repair, which waits for the append in progress")]
    AppendInFlight,
    #[error("sealed segment is not yet authenticated for publication")]
    ColdSealed(ColdSealed),
    #[error("packed catalog lock is poisoned: a holder panicked")]
    LockPoisoned,
    #[error("repack requires durable storage without pending deferred writes")]
    RepackUnsupported,
    #[error("repack inventory exceeds its {limit} record limit")]
    RepackInventoryLimit { limit: usize },
    #[error("repack plan no longer matches physical authority")]
    RepackStaleAuthority,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SealedSource {
    path: String,
    generation: u64,
    sequence: u64,
    segment: [u8; 32],
    stored_length: u64,
}
impl SealedSource {
    fn leaf(&self) -> &OsStr {
        OsStr::new(
            self.path
                .strip_prefix("segments/")
                .expect("sealed source in segments"),
        )
    }
}

/// An exact immutable file selected under the catalog writer; the file can be
/// authenticated without the writer, even if a repack later unlinks it.
#[derive(Debug)]
pub(crate) struct ColdSealed {
    source: SealedSource,
    file: File,
}

impl ColdSealed {
    fn authenticate(self) -> Result<(SealedSource, SegmentReader), CatalogError> {
        let reader = SegmentReader::open(self.file)?;
        if reader.id().0 != self.source.segment {
            return Err(CatalogError::Corrupt(
                "segment identity disagrees with catalog",
            ));
        }
        Ok((self.source, reader))
    }
}

pub(super) enum AdmissionError<E> {
    Catalog(CatalogError),
    Other(E),
}

impl<E> From<CatalogError> for AdmissionError<E> {
    fn from(error: CatalogError) -> Self {
        Self::Catalog(error)
    }
}

/// Where repack reads a record body from. `Segment` sorts first, so when a
/// loose object also has a segment copy, deduplication keeps the segment one.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum RecordSource {
    Segment([u8; 32]),
    Loose,
}

#[derive(Clone, Copy)]
struct RepackInventoryEntry {
    source: RecordSource,
    namespace: u8,
    kind: u16,
    digest: [u8; 32],
    logical_length: u64,
}

/// A record a segment holds, as its index lists it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ListedRecord {
    pub namespace: u8,
    pub kind: u16,
    pub digest: [u8; 32],
    pub logical_length: u64,
}

fn listed(entry: &SegmentIndexEntry) -> ListedRecord {
    ListedRecord {
        namespace: entry.namespace,
        kind: entry.kind,
        digest: entry.digest,
        logical_length: entry.logical_length,
    }
}

/// A validated loose metadata object offered to repack for absorption.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LooseMetadataRecord {
    pub digest: [u8; 32],
    pub kind: u16,
    pub logical_length: u64,
}

/// Metadata inputs to a structural repack.
pub(super) struct MetadataRepackInput<'a> {
    /// Planned physical delta bases: older target -> newer base.
    pub bases: &'a BTreeMap<[u8; 32], [u8; 32]>,
    /// Loose metadata objects to move into segments.
    pub loose: &'a [LooseMetadataRecord],
    /// Reads one loose object's verified canonical bytes.
    pub read_loose: &'a mut dyn FnMut([u8; 32]) -> Result<Vec<u8>, CatalogError>,
}

struct DeferredBulk {
    source: String,
    segment: BulkSegment,
}

type CatalogHead = Option<(u64, [u8; 32])>;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CatalogPhysicalAuthority {
    pub head: CatalogHead,
    pub content: PhysicalContentGeneration,
    pub active: ActivePublishedState,
}
type CatalogCheckpoint = (CatalogHead, ActivePublishedState, u64);
type LocatorRow = (u16, u64, u8, u64, u64, String);

/// What a keyed catalog read fetches.
#[derive(Clone, Copy, Debug)]
enum ReadMode {
    /// The verified logical payload, refused above `max` bytes before it is read.
    Payload { max: usize },
    /// Bind a whole content record to its file and entry without decoding.
    SelectContent,
    /// Bind a metadata record to the bounded sources that rebuild it, without
    /// reading or decoding any of them.
    SelectMetadata,
    /// Only the logical length from the authenticated index entry; no payload is read.
    Length { admitted: bool },
}

impl ReadMode {
    fn admits(self) -> bool {
        matches!(
            self,
            Self::SelectContent | Self::SelectMetadata | Self::Length { admitted: true }
        )
    }
}

/// A keyed catalog read's result, shaped by its [`ReadMode`].
enum Found {
    Payload(VerifiedPayload),
    SelectedContent(SelectedSegmentContent),
    SelectedMetadata(SelectedSegmentRecord),
    Length(u64),
}

/// A key's authenticated index entry, carrying its payload only in [`ReadMode::Payload`].
struct Authority {
    entry: SegmentIndexEntry,
    payload: Option<Found>,
}

impl Found {
    fn into_payload(self) -> VerifiedPayload {
        match self {
            Self::Payload(payload) => payload,
            _ => unreachable!("a payload read returns a payload"),
        }
    }

    fn into_length(self) -> u64 {
        match self {
            Self::Length(length) => length,
            _ => unreachable!("a length read returns a length"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CatalogRepackReport {
    pub no_op: bool,
    pub generation_before: u64,
    pub generation_after: u64,
    pub segments_before: usize,
    pub segments_after: usize,
    pub physical_bytes_before: u64,
    pub physical_bytes_after: u64,
    pub structural_records: u64,
    /// Number of source-body reads performed by the streaming rewrite.
    pub source_body_reads: u64,
    /// Peak simultaneously resident record bodies: the record being written,
    /// the previous one (usually its delta base), and at most one re-read base.
    pub max_resident_bodies: u64,
    pub bytes_written: u64,
    pub bytes_retired: u64,
    /// Metadata records stored as in-segment deltas, and their deepest chain.
    pub delta_records: u64,
    pub max_delta_depth: u8,
    /// Loose metadata objects whose bytes are now in the selected segments.
    /// Their loose files are redundant once the catalog head is durable.
    pub absorbed_loose: Vec<[u8; 32]>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CatalogRepackOptions {
    pub max_records: usize,
    pub target_segment_bytes: u64,
}

/// Opaque authority issued only after store-level pack authentication. Keeping
/// this distinct from a physical generation token prevents catalog-only callers
/// from authorizing content retirement.
pub(super) struct ValidatedContentGeneration<'a> {
    authority: PhysicalContentGeneration,
    manifest: &'a crate::ContentGenerationManifest,
}

impl<'a> ValidatedContentGeneration<'a> {
    pub(super) fn after_pack_verification(
        authority: PhysicalContentGeneration,
        manifest: &'a crate::ContentGenerationManifest,
    ) -> Self {
        Self {
            authority,
            manifest,
        }
    }

    fn manifest_for(
        &self,
        authority: PhysicalContentGeneration,
    ) -> Option<&'a crate::ContentGenerationManifest> {
        (self.authority == authority).then_some(self.manifest)
    }
}

/// A process-exclusive writer/read facade over a packed-store root.
pub(crate) struct PackedCatalog {
    held_catalogs: PrivateDirectory,
    held_segments: Arc<PrivateDirectory>,
    /// A second connection to the locator, for appends: an [`AppendJob`] takes it
    /// and writes its rows while `index` serves reads. This drops before `index`.
    append_index: Option<LocatorConnection>,
    index: LocatorConnection,
    /// Between [`Self::begin_append`] and [`Self::finish_append`].
    append_in_flight: bool,
    /// A synced, indexed frame not yet published because WAL restart was busy.
    append_pending: Option<PendingAppend>,
    loose_admissions: Option<Arc<LooseAdmissions>>,
    generation: Option<u64>,
    head: Option<[u8; 32]>,
    content_generation: PhysicalContentGeneration,
    /// Changes whenever a published record can move or go away: a repack or
    /// collection replaces the sealed segments, or loose files are retired.
    /// Appends and seals only add, and leave it alone. Process-local: a caller
    /// compares it between two admissions of one walk.
    representation_epoch: u64,
    /// Sorted by generation, then sequence.
    sealed_sources: Vec<SealedSource>,
    /// The sum of `sealed_sources`' stored lengths, kept with them.
    sealed_bytes: u64,
    sealed_readers: HashMap<[u8; 32], SegmentReader>,
    active: ActiveSegment,
    bulk: Option<DeferredBulk>,
    durability: Durability,
    settled: Option<SettledRoot>,
    active_target_bytes: u64,
    max_segment_entries: usize,
    max_segment_payload_bytes: u64,
    locator_rows: u64,
    head_flushed: bool,
    poisoned: bool,
    trace: Option<Arc<PackedStoreTraceCounters>>,
    #[cfg(test)]
    prepare_write_calls: usize,
    #[cfg(test)]
    sealed_authentications: usize,
    #[cfg(test)]
    seal_failpoint: Option<SealFailpoint>,
    #[cfg(test)]
    append_failpoint: Option<AppendFailpoint>,
    #[cfg(test)]
    append_pause: Option<AppendPause>,
    #[cfg(test)]
    deferred_failpoint: Option<DeferredFailpoint>,
    #[cfg(test)]
    close_failpoint: Option<CloseFailpoint>,
    #[cfg(test)]
    repack_failpoint: Option<RepackFailpoint>,
    /// The directories from `root` up to `/` exist from an earlier open but were not
    /// synced by this one; the first write syncs them (see [`Self::prepare_write`]).
    ancestors_pending: bool,
    /// Removed only after both checked locator closes report success.
    session: Session,
    /// The process-exclusive lock is dropped after the locator and session.
    _lock: File,
}

/// Removes the session marker when the catalog that wrote it closes or drops.
struct Session {
    root: Arc<PrivateDirectory>,
    clean: Arc<AtomicBool>,
    loose_admissions: Option<Arc<LooseAdmissions>>,
}

// At most this many loose write batches can be between their durable intent
// and settlement while holding no catalog lock. Never allocate per row or
// hold the catalog mutex across payload I/O or an await.
const MAX_LOOSE_ADMISSIONS: usize = 16;

#[derive(Default)]
struct LooseAdmissions {
    active: AtomicUsize,
    abandoned: AtomicBool,
}

pub(super) struct LooseAdmission {
    state: Option<Arc<LooseAdmissions>>,
    unsafely_abandoned: bool,
}

impl LooseAdmission {
    pub(super) fn expects_settlement(&mut self) {
        self.unsafely_abandoned = true;
    }

    /// All rows owned by this lease have been settled. A returned error or
    /// cancellation without settlement leaves recovery to a checked reopen.
    pub(super) fn finish(&mut self) {
        self.unsafely_abandoned = false;
    }
}

impl Drop for LooseAdmission {
    fn drop(&mut self) {
        if let Some(state) = &self.state {
            if self.unsafely_abandoned {
                state.abandoned.store(true, Ordering::Release);
            }
            state.active.fetch_sub(1, Ordering::Release);
        }
    }
}

impl Session {
    /// Whether the last catalog at `root` ended without closing, and the marker for
    /// this one. Called under the catalog's lock.
    fn begin(root: PrivateDirectory) -> Result<(bool, Self), CatalogError> {
        let name = OsStr::new(SESSION_FILE);
        let unclean = match root.create_file(name) {
            Ok(_) => false,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                // The marker's presence, not its bytes, indicates interrupted recovery.
                root.write_file(name, false)?;
                true
            }
            Err(error) => return Err(error.into()),
        };
        Ok((
            unclean,
            Self {
                root: Arc::new(root),
                clean: Arc::new(AtomicBool::new(true)),
                loose_admissions: None,
            },
        ))
    }

    fn set_clean(&self, clean: bool) {
        self.clean.store(clean, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn active_retirement_stays_with_the_locked_catalog_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("packed");
        fs::create_dir(&root).unwrap();
        let mut catalog = PackedCatalog::open(&root, Durability::Deferred).unwrap();
        let displaced = scratch.path().join("displaced");
        fs::rename(&root, &displaced).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join(NEXT_ACTIVE_FILE), b"unrelated").unwrap();

        retire_active(
            &catalog.session.root,
            &mut catalog.active,
            Durability::Deferred,
            false,
        )
        .unwrap();
        assert_eq!(fs::read(root.join(NEXT_ACTIVE_FILE)).unwrap(), b"unrelated");
        assert!(!root.join(ACTIVE_FILE).exists());
        let active = ActiveSegment::open_read_only(displaced.join(ACTIVE_FILE)).unwrap();
        assert_eq!(active.state().generation, 1);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn catalog_open_refuses_redirected_storage_before_provisioning() {
        use std::os::unix::fs::symlink;

        for name in ["packed", SEGMENTS_DIRECTORY, CATALOGS_DIRECTORY] {
            let scratch = tempfile::tempdir().unwrap();
            let root = scratch.path().join("packed");
            let unrelated = scratch.path().join("unrelated");
            fs::create_dir(&unrelated).unwrap();
            if name == "packed" {
                symlink(&unrelated, &root).unwrap();
            } else {
                fs::create_dir(&root).unwrap();
                symlink(&unrelated, root.join(name)).unwrap();
            }
            let opened = PackedCatalog::open(&root, Durability::Deferred);
            assert!(
                fs::read_dir(&unrelated).unwrap().next().is_none(),
                "wrote through {name}"
            );
            assert!(opened.is_err(), "accepted a redirected {name}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn interrupted_cleanup_uses_the_held_segment_directory_and_exact_names() {
        let scratch = tempfile::tempdir().unwrap();
        let segments = scratch.path().join(SEGMENTS_DIRECTORY);
        fs::create_dir(&segments).unwrap();
        let held = PrivateDirectory::open(&segments, false).unwrap();
        let displaced = scratch.path().join("displaced");
        fs::rename(&segments, &displaced).unwrap();
        fs::create_dir(&segments).unwrap();
        for name in [
            ".tmpDead01",
            "bulk-9.segment",
            "bulk-notes",
            "bulk-09.segment",
        ] {
            fs::write(displaced.join(name), b"original").unwrap();
            fs::write(segments.join(name), b"replacement").unwrap();
        }

        remove_interrupted_writes(&held, true, Durability::Deferred).unwrap();
        for name in [".tmpDead01", "bulk-9.segment"] {
            assert!(!displaced.join(name).exists());
            assert_eq!(fs::read(segments.join(name)).unwrap(), b"replacement");
        }
        for name in ["bulk-notes", "bulk-09.segment"] {
            assert_eq!(fs::read(displaced.join(name)).unwrap(), b"original");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn control_records_publish_in_the_held_directory_and_clean_failed_temps() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("packed");
        fs::create_dir(&root).unwrap();
        let held = PrivateDirectory::open(&root, false).unwrap();
        let displaced = scratch.path().join("displaced");
        fs::rename(&root, &displaced).unwrap();
        fs::create_dir(&root).unwrap();
        let head = Some((1, [1; 32]));
        write_catalog_head(&held, head, Durability::Durable).unwrap();
        assert_eq!(
            read_catalog_head(&PrivateDirectory::open(&displaced, false).unwrap()).unwrap(),
            head
        );
        assert!(!root.join(CATALOG_HEAD_FILE).exists());

        fs::create_dir(displaced.join(REPACK_INTENT_FILE)).unwrap();
        assert!(write_repack_intent(&held, head, (2, [2; 32]), Durability::Deferred).is_err());
        assert_eq!(fs::read_dir(&displaced).unwrap().count(), 2);
        assert!(displaced.join(REPACK_INTENT_FILE).is_dir());
        assert!(!root.join(REPACK_INTENT_FILE).exists());
    }

    #[test]
    fn snapshot_publication_accepts_only_identical_retries() {
        let scratch = tempfile::tempdir().unwrap();
        let root = PrivateDirectory::open(scratch.path(), false).unwrap();
        let catalogs = root
            .create_directory(OsStr::new(CATALOGS_DIRECTORY))
            .unwrap();
        let bytes = b"catalog snapshot";
        let digest =
            publish_catalog_bytes(&root, &catalogs, 0, bytes, Durability::Durable).unwrap();
        assert_eq!(
            publish_catalog_bytes(&root, &catalogs, 0, bytes, Durability::Deferred).unwrap(),
            digest
        );
        let path = scratch
            .path()
            .join(CATALOGS_DIRECTORY)
            .join(catalog_snapshot_name(0, &digest));
        fs::write(&path, b"catalog snapshot trailing byte").unwrap();
        assert!(matches!(
            publish_catalog_bytes(&root, &catalogs, 0, bytes, Durability::Deferred),
            Err(CatalogError::Corrupt("conflicting catalog retry"))
        ));
        assert_eq!(fs::read(path).unwrap(), b"catalog snapshot trailing byte");
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn deferred_bulk_creation_and_publication_use_the_held_segments_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let mut catalog = PackedCatalog::open(scratch.path(), Durability::Deferred).unwrap();
        let segments = scratch.path().join(SEGMENTS_DIRECTORY);
        let displaced = scratch.path().join("original");
        fs::rename(&segments, &displaced).unwrap();
        fs::create_dir(&segments).unwrap();
        let payload = wheat_core::VerifiedContent::new(b"deferred payload".as_slice());
        catalog
            .put_records(&[super::super::segment::CheckedRecord::content(payload)])
            .unwrap();
        assert!(displaced.join("bulk-0.segment").exists());
        catalog.finalize_bulk().unwrap();
        assert!(!displaced.join("bulk-0.segment").exists());
        assert_eq!(fs::read_dir(&displaced).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&segments).unwrap().count(), 0);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn recovery_refuses_a_linked_repack_intent() {
        let scratch = tempfile::tempdir().unwrap();
        let root = PrivateDirectory::open(scratch.path(), false).unwrap();
        let segments = root
            .create_directory(OsStr::new(SEGMENTS_DIRECTORY))
            .unwrap();
        let catalogs = root
            .create_directory(OsStr::new(CATALOGS_DIRECTORY))
            .unwrap();
        let installed = (1, [1; 32]);
        let current = Some(installed);
        let encoded = encode_repack_intent(&RepackIntent {
            old: None,
            new: catalog_ref(installed),
        })
        .unwrap();
        let unrelated = scratch.path().join("unrelated");
        let path = scratch.path().join(REPACK_INTENT_FILE);
        fs::write(&unrelated, &encoded).unwrap();
        std::os::unix::fs::symlink(&unrelated, &path).unwrap();
        assert!(
            recover_repack_intent(
                &root,
                &segments,
                &catalogs,
                current,
                Durability::Deferred,
                &mut || Ok(())
            )
            .is_err()
        );
        assert_eq!(fs::read_link(path).unwrap(), unrelated);
        assert_eq!(fs::read(unrelated).unwrap(), encoded);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn superseded_catalog_cleanup_stays_in_the_held_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let root = PrivateDirectory::open(scratch.path(), false).unwrap();
        let catalogs = root
            .create_directory(OsStr::new(CATALOGS_DIRECTORY))
            .unwrap();
        let digest =
            publish_catalog_bytes(&root, &catalogs, 0, b"snapshot", Durability::Deferred).unwrap();
        let path = scratch.path().join(CATALOGS_DIRECTORY);
        let displaced = scratch.path().join("displaced");
        fs::rename(&path, &displaced).unwrap();
        fs::create_dir(&path).unwrap();
        let name = catalog_snapshot_name(0, &digest);
        fs::write(path.join(&name), b"unrelated").unwrap();

        remove_superseded_catalog(&catalogs, Some((0, digest)), Durability::Durable).unwrap();
        assert!(!displaced.join(&name).exists());
        assert_eq!(fs::read(path.join(&name)).unwrap(), b"unrelated");
        remove_superseded_catalog(&catalogs, Some((0, digest)), Durability::Durable).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unreachable_snapshot_cleanup_uses_the_held_child() {
        let scratch = tempfile::tempdir().unwrap();
        let root = PrivateDirectory::open(scratch.path(), false).unwrap();
        let catalogs = root
            .create_directory(OsStr::new(CATALOGS_DIRECTORY))
            .unwrap();
        let snapshot = PhysicalCatalogSnapshot {
            generation: 0,
            segments: Vec::new(),
            content: no_content_generation(),
        };
        let digest =
            publish_physical_snapshot(&root, &catalogs, &snapshot, Durability::Deferred).unwrap();
        let path = scratch.path().join(CATALOGS_DIRECTORY);
        let displaced = scratch.path().join("displaced");
        fs::rename(&path, &displaced).unwrap();
        fs::create_dir(&path).unwrap();
        let name = catalog_snapshot_name(0, &digest);
        fs::copy(displaced.join(&name), path.join(&name)).unwrap();

        remove_unreachable_catalogs(
            &catalogs,
            Some((0, digest)),
            Durability::Durable,
            &mut || Ok(()),
        )
        .unwrap();
        assert!(displaced.join(&name).is_file());
        remove_unreachable_catalogs(&catalogs, None, Durability::Durable, &mut || Ok(())).unwrap();
        assert!(!displaced.join(&name).exists());
        assert!(path.join(&name).is_file());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn sealing_and_abandoned_staging_use_the_held_segments_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("packed");
        let mut catalog =
            PackedCatalog::create_test(&root, Durability::Durable, DEFAULT_ACTIVE_TARGET_BYTES)
                .unwrap();
        let payload = wheat_core::VerifiedContent::new(b"held segment".as_slice());
        catalog
            .put_records(&[CheckedRecord::content(payload)])
            .unwrap();
        let segments = root.join(SEGMENTS_DIRECTORY);
        let abandoned = SegmentBuilder::in_catalog(Arc::clone(&catalog.held_segments)).unwrap();
        let displaced = scratch.path().join("original");
        fs::rename(&segments, &displaced).unwrap();
        fs::create_dir(&segments).unwrap();
        let temp = fs::read_dir(&displaced)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name();
        fs::write(segments.join(&temp), b"replacement").unwrap();
        drop(abandoned);
        assert!(!displaced.join(&temp).exists());
        catalog.seal_active().unwrap();
        assert_eq!(fs::read_dir(displaced).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&segments).unwrap().count(), 1);
        assert_eq!(fs::read(segments.join(temp)).unwrap(), b"replacement");
    }

    #[test]
    fn an_unclean_close_leaves_the_session_marker() {
        let root = tempfile::tempdir().unwrap();
        let (unclean, session) =
            Session::begin(PrivateDirectory::open(root.path(), false).unwrap()).unwrap();
        assert!(!unclean);
        session.set_clean(false);
        drop(session);
        assert!(root.path().join(SESSION_FILE).is_file());
        let (unclean, session) =
            Session::begin(PrivateDirectory::open(root.path(), false).unwrap()).unwrap();
        assert!(unclean);
        drop(session);
        assert!(!root.path().join(SESSION_FILE).exists());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // A marker that cannot be removed only makes the next open check the locator.
        if self.clean.load(Ordering::Relaxed)
            && !self
                .loose_admissions
                .as_ref()
                .is_some_and(|state| state.abandoned.load(Ordering::Acquire))
        {
            let _ = self.root.unlink(OsStr::new(SESSION_FILE));
        }
    }
}

/// A [`PackedCatalog`] shared between threads. Writers take turns on `writer`; a
/// durable append does its I/O holding only that, so reads of published records
/// go on meanwhile instead of waiting out the append's fsyncs. Every operation
/// other than a read or a put is exclusive: it waits for any append to finish
/// and holds off the next.
pub(crate) struct SharedCatalog {
    writer: Mutex<()>,
    catalog: Mutex<PackedCatalog>,
}

/// Exclusive use of a [`SharedCatalog`]: no append is in progress.
pub(crate) struct ExclusiveCatalog<'a> {
    _writer: MutexGuard<'a, ()>,
    catalog: MutexGuard<'a, PackedCatalog>,
}

impl Deref for ExclusiveCatalog<'_> {
    type Target = PackedCatalog;

    fn deref(&self) -> &PackedCatalog {
        &self.catalog
    }
}

impl DerefMut for ExclusiveCatalog<'_> {
    fn deref_mut(&mut self) -> &mut PackedCatalog {
        &mut self.catalog
    }
}

impl SharedCatalog {
    pub(crate) fn new(catalog: PackedCatalog) -> Self {
        Self {
            writer: Mutex::new(()),
            catalog: Mutex::new(catalog),
        }
    }

    pub(crate) fn into_inner(self) -> Result<PackedCatalog, CatalogError> {
        self.catalog
            .into_inner()
            .map_err(|_| CatalogError::LockPoisoned)
    }

    /// Waits for any append to finish and holds off the next.
    pub(crate) fn exclusive(&self) -> Result<ExclusiveCatalog<'_>, CatalogError> {
        let writer = debug_span!("packed_writer_wait").in_scope(|| self.writer.lock());
        Ok(ExclusiveCatalog {
            _writer: writer.map_err(|_| CatalogError::LockPoisoned)?,
            catalog: self.lock()?,
        })
    }

    /// An admission window may yield a cold sealed file for authentication.
    /// Retry under the writer, caching its reader only if the source is still live.
    pub(super) fn admit<T, E>(
        &self,
        map_catalog: impl Fn(CatalogError) -> E,
        mut select: impl FnMut(&mut PackedCatalog) -> Result<T, AdmissionError<E>>,
    ) -> Result<T, E> {
        let mut authenticated: Option<(SealedSource, SegmentReader)> = None;
        loop {
            let selected = {
                let _hold;
                let mut catalog = self.exclusive().map_err(&map_catalog)?;
                _hold = tracing::debug_span!("publication_catalog_exclusive").entered();
                if let Some((source, reader)) = authenticated.take() {
                    let present = catalog
                        .sealed_sources
                        .binary_search_by_key(&(source.generation, source.sequence), |selected| {
                            (selected.generation, selected.sequence)
                        })
                        .is_ok_and(|index| catalog.sealed_sources[index] == source);
                    if !present {
                        return Err(map_catalog(
                            io::Error::new(
                                io::ErrorKind::WouldBlock,
                                "sealed segment changed during publication validation",
                            )
                            .into(),
                        ));
                    }
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        catalog.sealed_readers.entry(source.segment)
                    {
                        entry.insert(reader);
                        #[cfg(test)]
                        {
                            catalog.sealed_authentications += 1;
                        }
                    }
                }
                select(&mut catalog)
            };
            match selected {
                Err(AdmissionError::Catalog(CatalogError::ColdSealed(cold))) => {
                    authenticated = Some(cold.authenticate().map_err(&map_catalog)?);
                }
                Err(AdmissionError::Catalog(error)) => return Err(map_catalog(error)),
                Err(AdmissionError::Other(error)) => return Err(error),
                Ok(value) => return Ok(value),
            }
        }
    }

    /// Nonblocking probe for a payload-read observer in a single-store test.
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn test_writer_held(&self) -> bool {
        match self.writer.try_lock() {
            Ok(_) => false,
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("packed writer was poisoned"),
        }
    }

    /// The catalog between appends' steps. Only for reads: an append may be in
    /// progress.
    fn lock(&self) -> Result<MutexGuard<'_, PackedCatalog>, CatalogError> {
        debug_span!("packed_catalog_wait")
            .in_scope(|| self.catalog.lock())
            .map_err(|_| CatalogError::LockPoisoned)
    }

    /// See [`PackedCatalog::put_records`].
    pub(crate) fn put_records(
        &self,
        records: &[CheckedRecord<'_>],
    ) -> Result<Vec<AddedRecord>, CatalogError> {
        let mut exclusive = self.exclusive()?;
        if exclusive.durability == Durability::Deferred {
            return exclusive.put_records(records);
        }
        let ExclusiveCatalog {
            _writer: _turn,
            mut catalog,
        } = exclusive;
        let mut put = catalog.begin_durable_put(records)?;
        let added = put.added();
        while let Some(job) = catalog.next_append(&mut put)? {
            drop(catalog);
            let outcome = job.run();
            catalog = self.lock()?;
            catalog.finish_put_append(&put, outcome)?;
        }
        Ok(added)
    }

    /// Runs `read` beside any append in progress, or after it when the read needs
    /// the locator repaired.
    fn read<T>(
        &self,
        read: impl Fn(&mut PackedCatalog) -> Result<T, CatalogError>,
    ) -> Result<T, CatalogError> {
        let result = read(&mut *self.lock()?);
        match result {
            Err(CatalogError::AppendInFlight) => read(&mut *self.exclusive()?),
            result => result,
        }
    }

    /// See [`PackedCatalog::get`].
    pub(crate) fn get(
        &self,
        namespace: u8,
        digest: [u8; 32],
    ) -> Result<Option<VerifiedPayload>, CatalogError> {
        self.read(|catalog| catalog.get(namespace, digest))
    }

    /// See [`PackedCatalog::get_bounded`].
    pub(crate) fn get_bounded(
        &self,
        namespace: u8,
        digest: [u8; 32],
        max: usize,
    ) -> Result<Option<VerifiedPayload>, CatalogError> {
        self.read(|catalog| catalog.get_bounded(namespace, digest, max))
    }

    /// See [`PackedCatalog::logical_length`].
    pub(crate) fn logical_length(
        &self,
        namespace: u8,
        digest: [u8; 32],
    ) -> Result<Option<u64>, CatalogError> {
        self.read(|catalog| catalog.logical_length(namespace, digest))
    }

    /// The catalog for a read of its published state, beside any append in
    /// progress.
    pub(crate) fn published(&self) -> Result<MutexGuard<'_, PackedCatalog>, CatalogError> {
        self.lock()
    }
}

/// The prepared records of a durable put that are still to be appended.
struct DurablePut<'a> {
    prepared: Vec<PreparedSegmentRecord<'a>>,
}

impl DurablePut<'_> {
    /// The records this put adds: those the catalog did not hold.
    fn added(&self) -> Vec<AddedRecord> {
        self.prepared.iter().map(AddedRecord::of).collect()
    }
}

/// A record a put added to the catalog.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AddedRecord {
    pub(crate) namespace: u8,
    pub(crate) digest: [u8; 32],
    /// The bytes its payload takes in the segment.
    pub(crate) stored_length: u64,
}

impl AddedRecord {
    fn of(record: &PreparedSegmentRecord<'_>) -> Self {
        Self {
            namespace: record.logical.namespace,
            digest: record.logical.digest,
            stored_length: record.stored_length(),
        }
    }
}

/// The durable I/O of one append, done without the catalog: the frame written
/// to the active segment's log and synced, then the locator rows, on a
/// connection of the job's own.
struct AppendJob<'a> {
    durability: Durability,
    write: ActiveWrite<'a>,
    index: LocatorConnection,
    catalog_head: CatalogHead,
    locator_rows: u64,
    #[cfg(test)]
    failpoint: Option<AppendFailpoint>,
    #[cfg(test)]
    pause: Option<AppendPause>,
}

/// How far an [`AppendJob`] got: the segment write's outcome, then the locator
/// row count after indexing what it added, or the indexing error.
struct AppendOutcome {
    index: LocatorConnection,
    written: ActiveWritten,
    indexed: Result<u64, CatalogError>,
}

struct PendingAppend {
    written: ActiveWritten,
    locator_rows: u64,
}

fn is_wal_budget_busy(error: &CatalogError) -> bool {
    matches!(error, CatalogError::Database(rusqlite::Error::SqliteFailure(status, _))
        if status.code == rusqlite::ffi::ErrorCode::DatabaseBusy)
}

impl AppendJob<'_> {
    #[tracing::instrument(name = "packed_append", level = "debug", skip_all)]
    fn run(self) -> AppendOutcome {
        let Self {
            durability,
            write,
            index,
            catalog_head,
            locator_rows,
            #[cfg(test)]
            failpoint,
            #[cfg(test)]
            pause,
        } = self;
        #[cfg(test)]
        let pause_at = |point| {
            if let Some(pause) = pause.as_ref().filter(|pause| pause.at == point) {
                pause.wait();
            }
        };
        let written = debug_span!("packed_append_segment").in_scope(|| {
            let mut written = write.run();
            written.sync(durability);
            #[cfg(test)]
            if failpoint == Some(AppendFailpoint::Sync) {
                written.test_fail();
            }
            written
        });
        #[cfg(test)]
        pause_at(AppendPausePoint::SegmentWritten);
        let indexed = match written.appended() {
            None => Ok(locator_rows),
            #[cfg(test)]
            Some(_) if failpoint == Some(AppendFailpoint::Synced) => Err(CatalogError::Corrupt(
                "test failure after the synced append",
            )),
            Some((state, added)) => debug_span!("packed_append_index").in_scope(|| {
                index_appended_entries(&index, added, catalog_head, state, locator_rows)
            }),
        };
        #[cfg(test)]
        pause_at(AppendPausePoint::Indexed);
        AppendOutcome {
            index,
            written,
            indexed,
        }
    }
}

/// Where a test stops an [`AppendJob`].
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AppendPausePoint {
    /// The records are in the segment's log, which the catalog has not taken on.
    SegmentWritten,
    /// The locator holds the records' rows; the catalog has not taken them on.
    Indexed,
}

#[cfg(test)]
struct AppendPause {
    at: AppendPausePoint,
    reached: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
impl AppendPause {
    fn wait(&self) {
        // A test that has dropped its handle is not waiting to resume the append.
        if self.reached.send(()).is_ok() {
            let _ = self.resume.recv();
        }
    }
}

/// The test's side of an [`AppendPause`].
#[cfg(test)]
pub(crate) struct AppendPauseHandle {
    pub(crate) reached: std::sync::mpsc::Receiver<()>,
    pub(crate) resume: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AppendFailpoint {
    /// Syncing the written frame fails.
    Sync,
    /// Indexing fails after the frame is synced.
    Synced,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeferredFailpoint {
    IndexCommit,
    AfterCatalogHead,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SealFailpoint {
    SqliteAfterHead,
    DuringRetirement,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloseFailpoint {
    BeforeFinalize,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RepackFailpoint {
    AfterIntent,
    AfterHead,
}

#[derive(Clone, Copy)]
pub(super) enum Creation<'a> {
    /// The whole store, which the catalog's directory is in.
    Existing(&'a PrivateDirectory),
    /// The catalog's directory alone, without a store around it.
    #[cfg(test)]
    ExistingCatalog,
    OwnedStorage(&'a super::creation::FreshStore<'a>),
    #[cfg(test)]
    OwnedCatalog,
}

impl PackedCatalog {
    #[cfg(test)]
    pub(crate) fn create_test(
        root: impl AsRef<Path>,
        durability: Durability,
        target: u64,
    ) -> Result<Self, CatalogError> {
        let root = root.as_ref();
        let parent = PrivateDirectory::open(
            root.parent()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?,
            false,
        )?;
        let directory = parent.create_directory(
            root.file_name()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?,
        )?;
        Self::open_held_with_target(
            root,
            directory,
            durability,
            target,
            None,
            Creation::OwnedCatalog,
        )
    }

    #[cfg(test)]
    pub(crate) fn open(
        root: impl AsRef<Path>,
        durability: Durability,
    ) -> Result<Self, CatalogError> {
        Self::open_with_target(root, durability, DEFAULT_ACTIVE_TARGET_BYTES, None)
    }

    #[cfg(test)]
    fn open_with_target(
        root: impl AsRef<Path>,
        durability: Durability,
        active_target_bytes: u64,
        trace: Option<Arc<PackedStoreTraceCounters>>,
    ) -> Result<Self, CatalogError> {
        let root = root.as_ref();
        let directory = if cfg!(target_os = "macos") && durability == Durability::Durable {
            PrivateDirectory::open(root, false)?
        } else {
            PrivateDirectory::provision_without_sync(root)?
        };
        Self::open_held_with_target(
            root,
            directory,
            durability,
            active_target_bytes,
            trace,
            Creation::ExistingCatalog,
        )
    }

    pub(super) fn open_held(
        root: &Path,
        directory: PrivateDirectory,
        durability: Durability,
        trace: Option<Arc<PackedStoreTraceCounters>>,
        creation: Creation<'_>,
    ) -> Result<Self, CatalogError> {
        Self::open_held_with_target(
            root,
            directory,
            durability,
            DEFAULT_ACTIVE_TARGET_BYTES,
            trace,
            creation,
        )
    }

    fn open_held_with_target(
        root: &Path,
        directory: PrivateDirectory,
        durability: Durability,
        active_target_bytes: u64,
        trace: Option<Arc<PackedStoreTraceCounters>>,
        creation: Creation<'_>,
    ) -> Result<Self, CatalogError> {
        let strict = cfg!(target_os = "macos") && durability == Durability::Durable;
        let lock_name = OsStr::new(CATALOG_LOCK_FILE);
        let new = match creation {
            Creation::Existing(_) => false,
            #[cfg(test)]
            Creation::ExistingCatalog => false,
            Creation::OwnedStorage(fresh) => {
                fresh.verify_links(&directory)?;
                true
            }
            #[cfg(test)]
            Creation::OwnedCatalog => true,
        };
        // Don't even create a witness lock in an unadmitted existing store.
        // open_strict rechecks state under the held writer lock before SQLite.
        #[cfg(target_os = "macos")]
        if strict && !new && !directory.has_private_file(OsStr::new(LOCATOR_FILE))? {
            return Err(missing_locator_error(&directory)?);
        }
        let lock = if new {
            directory.create_read_write(lock_name)?
        } else {
            directory.write_file(lock_name, !strict)?
        };
        try_lock_exclusive(&lock)?;
        if directory
            .regular_file_len(OsStr::new(STAGED_LOCATOR_MARKER))?
            .is_some()
        {
            return Err(CatalogError::Corrupt(
                "interrupted private locator reconstruction",
            ));
        }
        let settled = match creation {
            Creation::Existing(storage) => SettledRoot::open(storage, &directory, durability)?,
            #[cfg(test)]
            Creation::ExistingCatalog => SettledRoot::open(&directory, &directory, durability)?,
            Creation::OwnedStorage(_) => SettledRoot::create(durability),
            #[cfg(test)]
            Creation::OwnedCatalog => SettledRoot::create(durability),
        };
        // On Darwin the locator is also the loose namespace ledger. Check it
        // before provisioning anything or touching independent recovery state.
        #[cfg(target_os = "macos")]
        let strict = if strict {
            let unclean = directory.has_private_file(OsStr::new(SESSION_FILE))?;
            if let Creation::OwnedStorage(fresh) = creation {
                fresh.verify(&directory, root)?;
            }
            if new {
                directory.names(|name, _, is_file| {
                    if name == lock_name && is_file {
                        Ok(())
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "fresh packed directory has other entries",
                        ))
                    }
                })?;
            }
            Some(open_strict(&directory, root, &lock, unclean, new)?)
        } else {
            None
        };
        let (held_segments, segments_created) =
            directory.ensure_child(OsStr::new(SEGMENTS_DIRECTORY))?;
        let (held_catalogs, catalogs_created) =
            directory.ensure_child(OsStr::new(CATALOGS_DIRECTORY))?;
        let created = segments_created || catalogs_created;
        let (unclean, mut session) = Session::begin(directory)?;
        // A failed open may have left recovery half completed, just as if the
        // process exited there. Do not let error unwinding erase this evidence.
        session.set_clean(false);
        // A new store's directories are synced at once. After a crash, recovery below
        // may write, and an open that created the directories may have crashed before
        // syncing them. Otherwise nothing is written yet, and a read-only command
        // never pays for the sync.
        let mut ancestors_pending = !(created || unclean);
        if !ancestors_pending {
            sync_created_ancestors(&session.root, durability)?;
        }

        // Recover the independent physical authority under the writer lock.
        // The locator's pending loose intents are recovered separately.
        #[cfg(test)]
        CATALOG_BEFORE_AUTHORITY.with(|hook| {
            if let Some(hook) = hook.take() {
                hook();
            }
        });
        let durable_head = match read_catalog_head(&session.root) {
            Ok(head) => head,
            Err(CatalogError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                let head = latest_catalog_head(&held_catalogs, &held_segments)?;
                write_catalog_head(&session.root, head, durability)?;
                head
            }
            Err(error) => return Err(error),
        };
        let authority = read_catalog_authority(&held_catalogs, durable_head)?;
        // The session marker is only a hint. A head observed on open does not
        // authorize retirement until its namespace and device barrier succeed.
        let mut head_flushed = false;
        let mut before_retiring = || {
            if !head_flushed {
                flush_recovery_head(&session.root, durability)?;
                head_flushed = true;
            }
            Ok(())
        };
        recover_repack_intent(
            &session.root,
            &held_segments,
            &held_catalogs,
            durable_head,
            durability,
            &mut before_retiring,
        )?;
        let mut active = recover_active(&session.root, durability, unclean)?;
        if active_was_sealed(&held_segments, authority.as_ref(), &active)? {
            if ancestors_pending {
                sync_created_ancestors(&session.root, durability)?;
                ancestors_pending = false;
            }
            before_retiring()?;
            retire_active(&session.root, &mut active, durability, false)?;
        }
        remove_interrupted_writes(&session.root, false, durability)?;
        remove_interrupted_writes(&held_segments, true, durability)?;
        remove_unreachable_publications(
            &held_segments,
            &held_catalogs,
            durable_head,
            authority.as_ref(),
            durability,
            &mut before_retiring,
        )?;

        let open_stock = || open_stock_locator(&session.root, root, durability, unclean);
        #[cfg(target_os = "macos")]
        let (mut index, mut append_index) = match strict {
            Some(locators) => locators,
            None => open_stock()?,
        };
        #[cfg(not(target_os = "macos"))]
        let (mut index, mut append_index) = open_stock()?;
        index.track_close(&session.clean, Some(&session.root));
        append_index.track_close(&session.clean, None);
        let loose_admissions = index
            .is_strict()
            .then(|| Arc::new(LooseAdmissions::default()));
        session.loose_admissions.clone_from(&loose_admissions);
        let sealed_sources = authority.as_ref().map_or_else(Vec::new, authority_sources);
        let sealed_bytes = stored_length_sum(&sealed_sources)?;
        let mut catalog = Self {
            held_catalogs,
            held_segments: Arc::new(held_segments),
            _lock: lock,
            index,
            append_index: Some(append_index),
            append_in_flight: false,
            append_pending: None,
            loose_admissions,
            generation: durable_head.map(|(generation, _)| generation),
            head: durable_head.map(|(_, digest)| digest),
            content_generation: authority
                .as_ref()
                .map_or_else(no_content_generation, |snapshot| snapshot.content),
            representation_epoch: 0,
            sealed_sources,
            sealed_bytes,
            sealed_readers: HashMap::new(),
            active,
            bulk: None,
            durability,
            settled,
            active_target_bytes,
            max_segment_entries: super::segment::MAX_SEGMENT_ENTRIES,
            max_segment_payload_bytes: MAX_SEGMENT_PAYLOAD_BYTES,
            locator_rows: 0,
            head_flushed,
            poisoned: false,
            trace,
            #[cfg(test)]
            prepare_write_calls: 0,
            #[cfg(test)]
            sealed_authentications: 0,
            #[cfg(test)]
            seal_failpoint: None,
            #[cfg(test)]
            append_failpoint: None,
            #[cfg(test)]
            append_pause: None,
            #[cfg(test)]
            deferred_failpoint: None,
            #[cfg(test)]
            close_failpoint: None,
            #[cfg(test)]
            repack_failpoint: None,
            ancestors_pending,
            session,
        };
        let authority = (durable_head, catalog.active.state());
        match catalog.read_checkpoint() {
            Ok(Some((head, active, rows))) if (head, active) == authority => {
                catalog.locator_rows = rows;
                if catalog.recount_locator_rows()? != rows {
                    catalog.rebuild_index()?;
                }
            }
            Err(error) if catalog.index.is_strict() => return Err(error),
            _ => catalog.rebuild_index()?,
        }
        catalog.session.set_clean(true);
        Ok(catalog)
    }

    #[cfg(test)]
    pub(crate) fn open_with_test_threshold(
        root: impl AsRef<Path>,
        durability: Durability,
        active_target_bytes: u64,
    ) -> Result<Self, CatalogError> {
        Self::open_with_target(root, durability, active_target_bytes, None)
    }

    #[cfg(test)]
    pub(crate) fn create_with_test_limits(
        root: impl AsRef<Path>,
        durability: Durability,
        active_target_bytes: u64,
        max_segment_entries: usize,
        max_segment_payload_bytes: u64,
    ) -> Result<Self, CatalogError> {
        let mut catalog = Self::create_test(root, durability, active_target_bytes)?;
        assert!(max_segment_entries <= super::segment::MAX_SEGMENT_ENTRIES);
        assert!(max_segment_payload_bytes <= MAX_SEGMENT_PAYLOAD_BYTES);
        catalog.max_segment_entries = max_segment_entries;
        catalog.max_segment_payload_bytes = max_segment_payload_bytes;
        Ok(catalog)
    }

    #[cfg(test)]
    pub(crate) fn test_set_seal_failpoint(&mut self, failpoint: SealFailpoint) {
        self.seal_failpoint = Some(failpoint);
    }

    #[cfg(test)]
    pub(crate) fn test_set_append_failpoint(&mut self, failpoint: AppendFailpoint) {
        self.append_failpoint = Some(failpoint);
    }

    /// Makes the next append stop at `at` until the test lets it go on.
    #[cfg(test)]
    pub(crate) fn test_pause_next_append(&mut self, at: AppendPausePoint) -> AppendPauseHandle {
        let (reached_sender, reached) = std::sync::mpsc::channel();
        let (resume, resume_receiver) = std::sync::mpsc::channel();
        self.append_pause = Some(AppendPause {
            at,
            reached: reached_sender,
            resume: resume_receiver,
        });
        AppendPauseHandle { reached, resume }
    }

    #[cfg(test)]
    pub(crate) fn test_set_deferred_failpoint(&mut self, failpoint: DeferredFailpoint) {
        self.deferred_failpoint = Some(failpoint);
    }

    #[cfg(test)]
    pub(crate) fn test_set_close_failpoint(&mut self, failpoint: CloseFailpoint) {
        self.close_failpoint = Some(failpoint);
    }

    #[cfg(test)]
    pub(crate) fn test_set_repack_failpoint(&mut self, failpoint: RepackFailpoint) {
        self.repack_failpoint = Some(failpoint);
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn test_locator_poison(&self) -> Option<rusqlite::Error> {
        self.index.check_status().err()
    }

    #[cfg(test)]
    pub(crate) fn test_locator_rows(&self) -> u64 {
        self.locator_rows
    }

    #[cfg(test)]
    pub(crate) fn test_checkpoint_locator_rows(&self) -> Result<u64, CatalogError> {
        Ok(self
            .read_checkpoint()?
            .ok_or(CatalogError::Corrupt("locator checkpoint not built"))?
            .2)
    }

    #[cfg(test)]
    pub(crate) fn test_counts(&self) -> Result<(u64, u64, u64), CatalogError> {
        let locator = self.recount_locator_rows()?;
        let sources = self.index.checked(|db| {
            db.query_row("SELECT count(*) FROM physical_source", [], |row| row.get(0))
        })?;
        let mut catalogs = 0;
        self.held_catalogs.names(|_, _, _| {
            catalogs += 1;
            Ok(())
        })?;
        Ok((locator, sources, catalogs))
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn test_prepare_write_calls(&self) -> usize {
        self.prepare_write_calls
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn test_seal_active(&mut self) -> Result<(), CatalogError> {
        self.seal_active()
    }

    /// Runs `sql` against the locator behind the catalog's back.
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn test_damage_locator(&self, sql: &str) -> Result<usize, CatalogError> {
        Ok(self.index.checked(|db| db.execute(sql, []))?)
    }

    #[cfg(test)]
    pub(crate) fn test_sealed_authentications(&self) -> usize {
        self.sealed_authentications
    }

    #[cfg(test)]
    pub(crate) fn test_reject_locator_rewrite(&self, digest: [u8; 32]) -> Result<(), CatalogError> {
        let digest = hex(&digest);
        self.index.checked(|db| {
            db.execute_batch(&format!(
                "CREATE TRIGGER preserve_existing_locator_update BEFORE UPDATE ON locator \
             WHEN OLD.digest = x'{digest}' \
             BEGIN SELECT RAISE(ABORT, 'existing locator updated'); END; \
             CREATE TRIGGER preserve_existing_locator_delete BEFORE DELETE ON locator \
             WHEN OLD.digest = x'{digest}' \
             BEGIN SELECT RAISE(ABORT, 'existing locator deleted'); END;"
            ))
        })?;
        Ok(())
    }

    /// Appends records according to the selected durability policy, and returns
    /// the ones the catalog did not hold before.
    ///
    /// Durable stores republish a crash-safe authenticated active tail. Deferred
    /// stores append payloads once to an unpublished bulk file and only emit its
    /// tail when it rolls or this catalog is consumed by `close`.
    pub(crate) fn put_records(
        &mut self,
        records: &[CheckedRecord<'_>],
    ) -> Result<Vec<AddedRecord>, CatalogError> {
        if self.durability == Durability::Deferred {
            return self.put_records_deferred(records);
        }
        self.put_records_durable(records)
    }

    fn put_records_durable(
        &mut self,
        records: &[CheckedRecord<'_>],
    ) -> Result<Vec<AddedRecord>, CatalogError> {
        let mut put = self.begin_durable_put(records)?;
        let added = put.added();
        while let Some(job) = self.next_append(&mut put)? {
            let outcome = job.run();
            self.finish_put_append(&put, outcome)?;
        }
        Ok(added)
    }

    /// Makes the directories from the catalog's root up to `/` durable, once, before
    /// the first write of an open that did not sync them: anything this store writes
    /// is only as durable as the directories holding it.
    pub(crate) fn prepare_write(&mut self) -> Result<(), CatalogError> {
        #[cfg(test)]
        {
            self.prepare_write_calls += 1;
        }
        self.index.check_status()?;
        self.check_abandoned_loose()?;
        self.resume_append()?;
        if self.ancestors_pending {
            sync_created_ancestors(&self.session.root, self.durability)?;
            self.ancestors_pending = false;
        }
        Ok(())
    }

    fn check_abandoned_loose(&self) -> Result<(), CatalogError> {
        if self
            .loose_admissions
            .as_ref()
            .is_some_and(|state| state.abandoned.load(Ordering::Acquire))
        {
            return Err(CatalogError::Poisoned);
        }
        Ok(())
    }

    pub(super) fn admit_loose_batch(&mut self) -> Result<LooseAdmission, CatalogError> {
        self.prepare_write()?;
        if let Some(state) = &self.loose_admissions {
            // The catalog lock serializes admission; only lease drops can
            // race this check, and they only decrease the active count.
            if state.active.load(Ordering::Acquire) >= MAX_LOOSE_ADMISSIONS {
                return Err(io::Error::from(io::ErrorKind::WouldBlock).into());
            }
        }
        Ok(self.track_loose_batch())
    }

    /// Synchronous retirement is a continuation of the head change that
    /// admitted it. It stays under the catalog lock and must not recheck WAL
    /// pressure or the cap on batches that run outside the lock.
    pub(super) fn track_loose_retirement(&self) -> Result<LooseAdmission, CatalogError> {
        self.check_abandoned_loose()?;
        Ok(self.track_loose_batch())
    }

    fn track_loose_batch(&self) -> LooseAdmission {
        if let Some(state) = &self.loose_admissions {
            state.active.fetch_add(1, Ordering::Relaxed);
        }
        LooseAdmission {
            state: self.loose_admissions.clone(),
            unsafely_abandoned: false,
        }
    }

    /// Prepares the `records` this catalog lacks, for [`Self::next_append`].
    fn begin_durable_put<'a>(
        &mut self,
        records: &[CheckedRecord<'a>],
    ) -> Result<DurablePut<'a>, CatalogError> {
        if self.poisoned && self.append_pending.is_none() {
            return Err(CatalogError::Poisoned);
        }
        self.prepare_write()?;
        if records.is_empty() {
            return Ok(DurablePut {
                prepared: Vec::new(),
            });
        }
        // Resolve and deduplicate keys before projecting the active size. A
        // duplicate-heavy batch must not cause a false pre-seal.
        let mut pending: Vec<CheckedRecord<'a>> = Vec::with_capacity(records.len());
        let mut pending_by_key: HashMap<(u8, [u8; 32]), usize> =
            HashMap::with_capacity(records.len());
        for checked in records {
            let record = checked.record();
            if let Some(&index) = pending_by_key.get(&(record.namespace, record.digest)) {
                let previous: SegmentRecord<'_> = pending[index].record();
                if previous.kind != record.kind || previous.bytes != record.bytes {
                    return Err(CatalogError::Corrupt(
                        "duplicate batch key has conflicting bytes",
                    ));
                }
                continue;
            }
            if let Some(existing) = self.get(record.namespace, record.digest)? {
                if existing.kind() != record.kind || existing.bytes() != record.bytes {
                    return Err(CatalogError::Corrupt(
                        "existing key differs from proposed bytes",
                    ));
                }
            } else {
                pending_by_key.insert((record.namespace, record.digest), pending.len());
                pending.push(*checked);
            }
        }
        // Prepare every new logical record exactly once. Partitioning and all
        // downstream writers operate on these stored bytes, while duplicate and
        // existing-key checks above deliberately compare the logical bytes.
        let prepared = pending
            .into_iter()
            .map(prepare_record)
            .collect::<Result<Vec<_>, _>>()?;
        // Reject any individually impossible record before sealing or appending
        // earlier records from this call. The target is advisory for one record,
        // but the format's count and stored-payload bounds are not.
        for record in &prepared {
            self.projected_physical_size(0, 0, 1, record.stored_length())?;
        }
        Ok(DurablePut { prepared })
    }

    /// The append of the next batch of `put`, sealing the active segment first
    /// when the batch does not fit it, or `None` when `put` is done.
    fn next_append<'a>(
        &mut self,
        put: &mut DurablePut<'a>,
    ) -> Result<Option<AppendJob<'a>>, CatalogError> {
        let prepared = &mut put.prepared;
        if prepared.is_empty() {
            return Ok(None);
        }
        // Partition at the catalog boundary. Adapters may submit arbitrarily
        // large batches; each active append remains bounded by the format and
        // target, while a record which cannot fit an empty segment still fails.
        let mut end = 0;
        let mut payload = 0_u64;
        while end < prepared.len() {
            let Some(next_payload) = payload.checked_add(prepared[end].stored_length()) else {
                break;
            };
            let projected = self.projected_physical_size(
                self.active.entries().len(),
                self.active.state().payload_bytes,
                end + 1,
                next_payload,
            );
            let fits = projected
                .as_ref()
                .is_ok_and(|&size| size <= self.active_target_bytes);
            if !fits && end != 0 {
                break;
            }
            if !fits && self.active.state().object_count != 0 {
                self.seal_active()?;
                payload = 0;
                end = 0;
                continue;
            }
            payload = next_payload;
            end += 1;
            if projected.is_ok_and(|size| size > self.active_target_bytes) {
                break;
            }
        }
        if end == 0 {
            return Err(SegmentError::TooLarge.into());
        }
        self.begin_append(prepared.drain(..end).collect()).map(Some)
    }

    /// Finishes one append of `put`, then seals the active segment when the rest of
    /// `put` will not fit or the segment is full.
    fn finish_put_append(
        &mut self,
        put: &DurablePut<'_>,
        outcome: AppendOutcome,
    ) -> Result<(), CatalogError> {
        self.finish_append(outcome)?;
        if !put.prepared.is_empty()
            || self.active.state().total_length >= self.active_target_bytes
            || self.active.should_seal()
        {
            self.seal_active()?;
        }
        Ok(())
    }

    fn projected_physical_size(
        &self,
        existing_count: usize,
        existing_payload: u64,
        additional_count: usize,
        additional_payload: u64,
    ) -> Result<u64, CatalogError> {
        let count = existing_count
            .checked_add(additional_count)
            .ok_or(SegmentError::TooManyEntries)?;
        if count > self.max_segment_entries {
            return Err(SegmentError::TooManyEntries.into());
        }
        let payload = existing_payload
            .checked_add(additional_payload)
            .ok_or(SegmentError::TooLarge)?;
        if payload > self.max_segment_payload_bytes {
            return Err(SegmentError::TooLarge.into());
        }
        // Active segments hold whole records only; deltas are written by repack.
        Ok(super::segment::projected_total_length(count, 0, payload)?)
    }

    /// Starts one durable append of `records` to the active segment. The returned
    /// job does its I/O without this catalog, which keeps serving reads of
    /// published records until [`Self::finish_append`] takes the job's outcome.
    /// Nothing else may change the catalog in between.
    fn begin_append<'a>(
        &mut self,
        records: Vec<PreparedSegmentRecord<'a>>,
    ) -> Result<AppendJob<'a>, CatalogError> {
        self.index.check_status()?;
        self.index.retry_wal_budget()?;
        assert!(
            !self.append_in_flight && self.append_pending.is_none(),
            "one append at a time"
        );
        let intended_generation = self
            .active
            .state()
            .generation
            .checked_add(1)
            .ok_or(CatalogError::Corrupt("active generation overflow"))?;
        let prepared = self
            .active
            .prepare_prepared_append(records, intended_generation)?;
        let index = self
            .append_index
            .take()
            .ok_or(CatalogError::Corrupt("append index connection is in use"))?;
        let write = match self.active.begin_append(prepared) {
            Ok(Ok(write)) => write,
            Ok(Err(_)) => unreachable!("a prepared append of new records writes them"),
            Err(error) => {
                self.append_index = Some(index);
                return Err(error.into());
            }
        };
        // From the frame's write onward an error can leave observable state
        // behind. Keep this instance closed to writes until the segment and the
        // derived index both have the append.
        self.poison_writer();
        self.append_in_flight = true;
        if let Some(trace) = &self.trace {
            trace.durable_append();
        }
        Ok(AppendJob {
            durability: self.durability,
            write,
            index,
            catalog_head: self.generation.zip(self.head),
            locator_rows: self.locator_rows,
            #[cfg(test)]
            failpoint: self.append_failpoint,
            #[cfg(test)]
            pause: self.append_pause.take(),
        })
    }

    /// Publishes what an [`AppendJob`] appended, or truncates its failed frame.
    fn finish_append(&mut self, outcome: AppendOutcome) -> Result<(), CatalogError> {
        self.append_index = Some(outcome.index);
        self.append_in_flight = false;
        if self.index.is_strict() && outcome.written.appended().is_some() {
            // Do not publish a synced but ambiguously indexed frame in memory.
            // Keep its verified bytes for recovery instead. The primary mutex
            // gives us a cooperative reader gap for WAL checkpoint/restart.
            self.index.check_status()?;
            let locator_rows = outcome.indexed?;
            if let Err(error) = self.index.enforce_wal_budget() {
                if is_wal_budget_busy(&error) {
                    // A reader prevented WAL restart after a checked commit.
                    // Retain the verified frame, but keep it invisible until the
                    // budget clears: even a caller's contains shortcut must not
                    // acknowledge the uncompleted put.
                    self.append_pending = Some(PendingAppend {
                        written: outcome.written,
                        locator_rows,
                    });
                }
                return Err(error);
            }
            self.active.finish_append(outcome.written)?;
            self.locator_rows = locator_rows;
        } else {
            // For an unsuccessful segment write, let ActiveSegment truncate
            // the failed frame and return the original file error.
            self.active.finish_append(outcome.written)?;
            self.locator_rows = outcome.indexed?;
        }
        self.finish_writer();
        Ok(())
    }

    /// Retries WAL backpressure before a write. A parked append is published
    /// exactly once, only if the retry clears the outstanding checkpoint.
    fn resume_append(&mut self) -> Result<(), CatalogError> {
        if let Err(error) = self.index.retry_wal_budget() {
            if !is_wal_budget_busy(&error) {
                // A fatal retry error is not resumable. Retain the on-disk
                // frame for recovery and keep the catalog and session poisoned.
                self.append_pending = None;
            }
            return Err(error);
        }
        if let Some(pending) = self.append_pending.take() {
            self.active.finish_append(pending.written)?;
            self.locator_rows = pending.locator_rows;
            self.finish_writer();
        }
        Ok(())
    }

    fn put_records_deferred(
        &mut self,
        records: &[CheckedRecord<'_>],
    ) -> Result<Vec<AddedRecord>, CatalogError> {
        if self.poisoned {
            return Err(CatalogError::Poisoned);
        }
        self.prepare_write()?;
        let mut added = Vec::new();
        if let Some(trace) = &self.trace {
            trace.deferred_put(records.len());
        }
        for checked in records {
            let record = checked.record();
            if let Some(existing) = self.get(record.namespace, record.digest)? {
                if let Some(trace) = &self.trace {
                    trace.deferred_duplicate();
                }
                if existing.kind() != record.kind || existing.bytes() != record.bytes {
                    return Err(CatalogError::Corrupt(
                        "existing key differs from proposed bytes",
                    ));
                }
                continue;
            }
            let prepared = prepare_record(*checked)?;
            let record_length = prepared.stored_length();
            let record = AddedRecord::of(&prepared);
            if self.bulk.is_none() {
                self.create_bulk()?;
            }
            let must_roll = {
                let bulk = self.bulk.as_ref().expect("bulk was created");
                !bulk.segment.is_empty()
                    && match bulk.segment.projected_physical_size(1, record_length) {
                        Ok(length) => length > self.active_target_bytes,
                        Err(_) => true,
                    }
            };
            if must_roll {
                if let Some(trace) = &self.trace {
                    trace.bulk_roll();
                }
                self.finalize_bulk()?;
                self.create_bulk()?;
            }
            // An append can partially write before reporting an I/O error. Do not
            // permit this handle to finalize or publish that file unless its row
            // transaction also commits.
            self.poison_writer();
            let bulk = self.bulk.as_mut().expect("bulk was created");
            let append_started = Instant::now();
            let entry = bulk.segment.append_prepared(prepared)?;
            if let Some(trace) = &self.trace {
                trace.deferred_append();
                trace.deferred_append_duration(append_started.elapsed());
            }
            let transaction_started = Instant::now();
            self.index.transaction(|index| {
                insert_source_entries(index, &bulk.source, std::slice::from_ref(&entry))?;
                #[cfg(test)]
                if self.deferred_failpoint == Some(DeferredFailpoint::IndexCommit) {
                    return Err(CatalogError::Corrupt(
                        "test deferred index transaction failure",
                    ));
                }
                Ok(())
            })?;
            if let Some(trace) = &self.trace {
                trace.deferred_index_transaction();
                trace.deferred_index_transaction_duration(transaction_started.elapsed());
            }
            self.locator_rows = self
                .locator_rows
                .checked_add(1)
                .ok_or(CatalogError::Corrupt("locator count overflow"))?;
            self.finish_writer();
            added.push(record);
        }
        Ok(added)
    }

    fn create_bulk(&mut self) -> Result<(), CatalogError> {
        let generation = self
            .generation
            .map_or(Some(0), |value| value.checked_add(1))
            .ok_or(CatalogError::Corrupt("generation overflow"))?;
        let name = format!("{BULK_FILE_PREFIX}{generation}.segment");
        let file = self.held_segments.create_read_write(OsStr::new(&name))?;
        self.bulk = Some(DeferredBulk {
            segment: BulkSegment::create(file)?,
            source: format!("segments/{name}"),
        });
        Ok(())
    }

    pub(super) fn finalize_bulk(&mut self) -> Result<(), CatalogError> {
        self.index.check_status()?;
        if self.poisoned {
            return Err(CatalogError::Poisoned);
        }
        let Some(bulk) = self.bulk.take() else {
            return Ok(());
        };
        if bulk.segment.is_empty() {
            return Ok(());
        }
        self.poison_writer();
        let started = Instant::now();
        let finalized = bulk.segment.finalize()?;
        let result = self.publish_finalized_bulk(finalized, &bulk.source);
        if let Some(trace) = &self.trace {
            trace.bulk_finalization();
            trace.bulk_finalization_duration(started.elapsed());
        }
        result
    }

    fn publish_finalized_bulk(
        &mut self,
        finalized: FinalizedBulk,
        old_source: &str,
    ) -> Result<(), CatalogError> {
        let generation = self
            .generation
            .map_or(Some(0), |value| value.checked_add(1))
            .ok_or(CatalogError::Corrupt("generation overflow"))?;
        let segment_name = sealed_segment_name(generation, 0, &finalized.id.0);
        let bulk_name = old_source
            .strip_prefix("segments/")
            .expect("bulk source in segments");
        self.held_segments
            .replace(OsStr::new(bulk_name), OsStr::new(&segment_name))?;
        let superseded = self.generation.zip(self.head);
        let digest = self.publish_appended_authority(
            generation,
            finalized.id.0,
            finalized.metadata.total_length,
        )?;
        write_catalog_head(
            &self.session.root,
            Some((generation, digest)),
            self.durability,
        )?;
        #[cfg(test)]
        if self.deferred_failpoint == Some(DeferredFailpoint::AfterCatalogHead) {
            return Err(CatalogError::Corrupt(
                "test deferred failure after catalog head",
            ));
        }
        let new_source = format!("segments/{segment_name}");
        self.index.transaction(|index| {
            index.checked(|db| {
                db.execute(
                    "UPDATE physical_source SET path=?1 WHERE path=?2",
                    params![new_source, old_source],
                )
            })?;
            // Records buffered into compressed blocks were indexed with placeholder
            // locations when they were put; their places are known only now.
            insert_source_entries(index, &new_source, &finalized.block_entries)?;
            write_checkpoint(
                index,
                Some((generation, digest)),
                self.active.state(),
                self.locator_rows,
            )
        })?;
        self.generation = Some(generation);
        self.head = Some(digest);
        self.push_sealed(SealedSource {
            path: new_source,
            generation,
            sequence: 0,
            segment: finalized.id.0,
            stored_length: finalized.metadata.total_length,
        })?;
        remove_superseded_catalog(&self.held_catalogs, superseded, self.durability)?;
        self.finish_writer();
        Ok(())
    }

    pub(crate) fn get(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
    ) -> Result<Option<VerifiedPayload>, CatalogError> {
        self.get_bounded(namespace, digest, usize::MAX)
    }

    pub(crate) fn get_bounded(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
        max: usize,
    ) -> Result<Option<VerifiedPayload>, CatalogError> {
        Ok(self
            .read_traced(namespace, digest, ReadMode::Payload { max })?
            .map(Found::into_payload))
    }

    /// Binds a published metadata record to its physical sources for
    /// structural admission. The caller reads, decodes and hashes it after it
    /// releases the catalog.
    pub(super) fn select_metadata(
        &mut self,
        digest: [u8; 32],
    ) -> Result<Option<SelectedSegmentRecord>, CatalogError> {
        Ok(self
            .read_traced(METADATA_NAMESPACE, digest, ReadMode::SelectMetadata)?
            .map(|found| match found {
                Found::SelectedMetadata(record) => record,
                _ => unreachable!("a selection returns a held metadata record"),
            }))
    }

    pub(super) fn select_content(
        &mut self,
        digest: [u8; 32],
    ) -> Result<Option<SelectedSegmentContent>, CatalogError> {
        Ok(self
            .read_traced(
                super::segment::CONTENT_NAMESPACE,
                digest,
                ReadMode::SelectContent,
            )?
            .map(|found| match found {
                Found::SelectedContent(content) => content,
                _ => unreachable!("a selection returns a held content record"),
            }))
    }

    /// The logical length of a record, from its authenticated index entry. The payload
    /// is not read, so callers that only need sizes do not pay for the bytes.
    pub(crate) fn logical_length(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
    ) -> Result<Option<u64>, CatalogError> {
        Ok(self
            .read_traced(namespace, digest, ReadMode::Length { admitted: false })?
            .map(Found::into_length))
    }

    pub(super) fn contains_admitted_content(
        &mut self,
        digest: [u8; 32],
    ) -> Result<bool, CatalogError> {
        Ok(self
            .read_traced(
                super::segment::CONTENT_NAMESPACE,
                digest,
                ReadMode::Length { admitted: true },
            )?
            .is_some())
    }

    fn read_traced(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
        mode: ReadMode,
    ) -> Result<Option<Found>, CatalogError> {
        let started = Instant::now();
        if let Some(trace) = &self.trace {
            trace.catalog_get();
        }
        let result = self.read_keyed(namespace, digest, mode);
        if let Some(trace) = &self.trace {
            trace.catalog_lookup_duration(started.elapsed());
        }
        result
    }

    fn read_keyed(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
        mode: ReadMode,
    ) -> Result<Option<Found>, CatalogError> {
        self.index.check_status()?;
        if mode.admits() {
            return self.read_published(namespace, digest, mode);
        }
        let bulk_hit = match (self.bulk.as_mut(), mode) {
            (Some(bulk), ReadMode::Payload { max }) => bulk
                .segment
                .lookup_bounded(namespace, digest, max)?
                .map(Found::Payload),
            (Some(bulk), ReadMode::Length { .. }) => bulk
                .segment
                .logical_length(namespace, digest)
                .map(Found::Length),
            // No bulk, or a selection, which `read_published` answered.
            _ => None,
        };
        if let Some(found) = bulk_hit {
            if let Some(trace) = &self.trace {
                trace.catalog_bulk_hit();
            }
            return Ok(Some(found));
        }
        if self.append_in_flight || self.append_pending.is_some() {
            return self.read_beside_append(namespace, digest, mode);
        }
        for attempt in 0..2 {
            let location = self.lookup_locator(namespace, digest);
            if self.index.is_strict() && location.is_err() {
                return location.map(|_| None);
            }
            if let Ok(location) = location {
                if location.is_none()
                    && self
                        .lookup_authority(namespace, digest, None, mode)?
                        .is_some()
                {
                    if attempt == 0 {
                        self.prepare_write()?;
                        self.rebuild_index()?;
                        continue;
                    }
                    return Err(CatalogError::Corrupt("locator misses authoritative object"));
                }
                match self.read_authoritative_location(namespace, digest, location.as_ref(), mode) {
                    Ok(value) => {
                        if value.is_some()
                            && let Some(trace) = &self.trace
                        {
                            trace.catalog_locator_hit();
                        }
                        return Ok(value);
                    }
                    Err(CatalogError::Corrupt(_)) | Err(CatalogError::Database(_))
                        if attempt == 0 => {}
                    Err(error) => return Err(error),
                }
            } else if attempt != 0 {
                return location.map(|_| None);
            }
            self.prepare_write()?;
            self.rebuild_index()?;
        }
        unreachable!()
    }

    /// The read of every admitting mode: one indexed locator lookup, then the
    /// exact source it names, checked against that source's authenticated index.
    ///
    /// This never repairs. A locator that cannot be read, or that disagrees with
    /// its source, refuses the admission, and a missing row is a missing record:
    /// scanning the segments for it, or rebuilding the locator, costs time
    /// proportional to the store while every other user waits. Diagnostic reads
    /// ([`Self::read_keyed`]) and reopening the store repair it.
    fn read_published(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
        mode: ReadMode,
    ) -> Result<Option<Found>, CatalogError> {
        let Some(location) = self.lookup_locator(namespace, digest)? else {
            return Ok(None);
        };
        // An append commits its locator rows before it publishes its frame.
        // Until then the record is absent, not in conflict.
        if location.5 == ACTIVE_FILE
            && (self.append_in_flight || self.append_pending.is_some())
            && self.active.entry(namespace, digest).is_none()
        {
            return Ok(None);
        }
        // Rows of a deferred bulk precede its publication in the same way.
        if self
            .bulk
            .as_ref()
            .is_some_and(|bulk| bulk.source == location.5)
        {
            return Ok(None);
        }
        let found = self.read_authoritative_location(namespace, digest, Some(&location), mode)?;
        if let Some(trace) = &self.trace {
            trace.catalog_locator_hit();
        }
        Ok(found)
    }

    /// The live sealed source a locator names, in O(log segments).
    fn sealed_source_index(&self, path: &str) -> Option<usize> {
        let name = path.strip_prefix(SEGMENTS_DIRECTORY)?.strip_prefix('/')?;
        let mut parts = name.splitn(3, '-');
        let generation: u64 = parts.next()?.parse().ok()?;
        let sequence: u64 = parts.next()?.parse().ok()?;
        self.sealed_sources
            .binary_search_by_key(&(generation, sequence), |source| {
                (source.generation, source.sequence)
            })
            .ok()
            .filter(|&index| self.sealed_sources[index].path == path)
    }

    /// A keyed read while an [`AppendJob`] runs or its frame awaits WAL restart.
    /// The locator may already hold rows that the active segment has not published:
    /// they read as absent, as they are until the append finishes. Where the
    /// normal path would repair the locator, this returns
    /// [`CatalogError::AppendInFlight`] instead.
    fn read_beside_append(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
        mode: ReadMode,
    ) -> Result<Option<Found>, CatalogError> {
        let found = |authority: Authority| match authority.payload {
            Some(payload) => payload,
            None => Found::Length(authority.entry.logical_length),
        };
        if let Some(authority) =
            self.lookup_authority(namespace, digest, Some(ACTIVE_FILE), mode)?
        {
            return Ok(Some(found(authority)));
        }
        let location = self.lookup_locator(namespace, digest).map_err(|error| {
            if self.index.is_strict() {
                error
            } else {
                CatalogError::AppendInFlight
            }
        })?;
        match location {
            Some(location) if location.5 != ACTIVE_FILE => {
                match self.read_authoritative_location(namespace, digest, Some(&location), mode) {
                    Err(CatalogError::Corrupt(_) | CatalogError::Database(_)) => {
                        Err(CatalogError::AppendInFlight)
                    }
                    result => result,
                }
            }
            // No row, or a row of a record still being appended. Either way the
            // key is absent unless a sealed segment holds it, which would mean
            // the locator is stale.
            _ => match self.lookup_authority(namespace, digest, None, mode)? {
                Some(_) => Err(CatalogError::AppendInFlight),
                None => Ok(None),
            },
        }
    }

    fn lookup_locator(
        &self,
        namespace: u8,
        digest: [u8; 32],
    ) -> Result<Option<LocatorRow>, CatalogError> {
        Ok(self.index.checked(|db| {
            db.prepare_cached(LOOKUP)?
                .query_row(params![namespace, digest.as_slice()], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })
                .optional()
        })?)
    }

    fn read_authoritative_location(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
        locator: Option<&LocatorRow>,
        mode: ReadMode,
    ) -> Result<Option<Found>, CatalogError> {
        let Some((kind, offset, codec, stored_length, logical_length, source)) = locator else {
            // The locator checkpoint is advanced in the same SQLite transaction as
            // its rows. Once it matches the authenticated catalog and active heads,
            // a miss is authoritative derived state; scanning and reauthenticating
            // every sealed pack here makes new-object ingestion quadratic after the
            // first rollover.
            return Ok(None);
        };
        if *stored_length > MAX_SEGMENT_PAYLOAD_BYTES {
            return Err(CatalogError::Corrupt(
                "locator stored length exceeds segment limit",
            ));
        }
        if let ReadMode::Payload { max } = mode
            && *logical_length > max as u64
        {
            return Err(CatalogError::Segment(SegmentError::ReadLimit {
                minimum: usize::try_from(*logical_length).unwrap_or(usize::MAX),
            }));
        }
        let Some(Authority { entry, payload }) =
            self.lookup_authority(namespace, digest, Some(source), mode)?
        else {
            return Err(CatalogError::Corrupt(
                "locator source or key is not authoritative",
            ));
        };
        if entry.kind != *kind
            || entry.offset != *offset
            || entry.codec != *codec
            || entry.stored_length != *stored_length
            || entry.logical_length != *logical_length
        {
            return Err(CatalogError::Corrupt(
                "locator disagrees with authoritative index",
            ));
        }
        // The source's reader verified the payload as it read it.
        Ok(Some(match payload {
            Some(payload) => payload,
            None => Found::Length(entry.logical_length),
        }))
    }

    /// The authenticated index entry for a key, with its payload only in
    /// [`ReadMode::Payload`].
    fn lookup_authority(
        &mut self,
        namespace: u8,
        digest: [u8; 32],
        requested_source: Option<&str>,
        mode: ReadMode,
    ) -> Result<Option<Authority>, CatalogError> {
        if requested_source.is_none_or(|source| source == ACTIVE_FILE) {
            let found = match mode {
                ReadMode::Payload { max } => self
                    .active
                    .lookup_entry_bounded(namespace, digest, max)?
                    .map(|(entry, bytes)| Authority {
                        entry,
                        payload: Some(Found::Payload(bytes)),
                    }),
                ReadMode::SelectContent => {
                    self.active
                        .select_content(digest)?
                        .map(|(entry, selected)| Authority {
                            entry,
                            payload: Some(Found::SelectedContent(selected)),
                        })
                }
                ReadMode::SelectMetadata => {
                    self.active
                        .select_record(namespace, digest)?
                        .map(|(entry, selected)| Authority {
                            entry,
                            payload: Some(Found::SelectedMetadata(selected)),
                        })
                }
                ReadMode::Length { .. } => {
                    self.active.entry(namespace, digest).map(|entry| Authority {
                        entry: entry.clone(),
                        payload: None,
                    })
                }
            };
            if let Some(found) = found {
                return Ok(Some(found));
            }
            if requested_source.is_some() {
                return Ok(None);
            }
        }

        let requested_index = match requested_source {
            Some(path) => Some(
                self.sealed_source_index(path)
                    .ok_or(CatalogError::Corrupt("non-canonical locator source path"))?,
            ),
            None => None,
        };
        let start = requested_index.unwrap_or(0);
        let end = requested_index.map_or(self.sealed_sources.len(), |index| index + 1);
        for index in start..end {
            let source = &self.sealed_sources[index];
            if !self.sealed_readers.contains_key(&source.segment) {
                let cold = self.hold_cold_sealed(source)?;
                if mode.admits() {
                    return Err(CatalogError::ColdSealed(cold));
                }
                let (_, reader) = cold.authenticate()?;
                #[cfg(test)]
                {
                    self.sealed_authentications += 1;
                }
                self.sealed_readers.insert(source.segment, reader);
            }
            let reader = self
                .sealed_readers
                .get_mut(&source.segment)
                .expect("reader was inserted");
            let found = match mode {
                ReadMode::Payload { max } => reader
                    .lookup_entry_bounded(namespace, digest, max)?
                    .map(|(entry, bytes)| Authority {
                        entry: entry.clone(),
                        payload: Some(Found::Payload(bytes)),
                    }),
                ReadMode::SelectContent => {
                    reader
                        .select_content(digest)?
                        .map(|(entry, selected)| Authority {
                            entry,
                            payload: Some(Found::SelectedContent(selected)),
                        })
                }
                ReadMode::SelectMetadata => {
                    reader
                        .select_record(namespace, digest)?
                        .map(|(entry, selected)| Authority {
                            entry: entry.clone(),
                            payload: Some(Found::SelectedMetadata(selected)),
                        })
                }
                ReadMode::Length { .. } => reader.entry(namespace, digest).map(|entry| Authority {
                    entry: entry.clone(),
                    payload: None,
                }),
            };
            if let Some(found) = found {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    fn seal_active(&mut self) -> Result<(), CatalogError> {
        self.index.check_status()?;
        if self.active.state().object_count == 0 {
            return Ok(());
        }
        self.index.retry_wal_budget()?;
        // From this point onward a returned filesystem, sync, publication, or
        // derived-index error may have left durable state behind.
        self.poison_writer();
        let generation = self
            .generation
            .map_or(Some(0), |value| value.checked_add(1))
            .ok_or(CatalogError::Corrupt("generation overflow"))?;

        // Rebuild the segment with block compression via SegmentBuilder instead
        // of raw-copying the active file. This ensures every sealed segment
        // benefits from block compression of small structural records.
        let sealed = self.rebuild_active_as_block_compressed()?;

        let segment_name = format!("{}-0-{}{}", generation, hex(&sealed.id.0), SEGMENT_SUFFIX);
        let file = sealed
            .file
            .install(OsStr::new(&segment_name), self.durability, true)?;
        let reader = SegmentReader::open(file)?;
        if reader.id() != sealed.id
            || reader.metadata().total_length != sealed.metadata.total_length
        {
            return Err(CatalogError::Corrupt("sealed segment identity"));
        }
        if self.durability == Durability::Durable {
            self.held_segments.sync()?;
        }

        let superseded = self.generation.zip(self.head);
        let digest =
            self.publish_appended_authority(generation, sealed.id.0, sealed.metadata.total_length)?;
        write_catalog_head(
            &self.session.root,
            Some((generation, digest)),
            self.durability,
        )?;
        self.generation = Some(generation);
        self.head = Some(digest);
        let sealed_source = format!("segments/{segment_name}");
        self.push_sealed(SealedSource {
            path: sealed_source.clone(),
            generation,
            sequence: 0,
            segment: sealed.id.0,
            stored_length: sealed.metadata.total_length,
        })?;
        self.sealed_readers.insert(sealed.id.0, reader);
        #[cfg(test)]
        {
            self.sealed_authentications += 1;
        }
        // Keep this handle poisoned until replacement and derived-state repair
        // both complete, so every returned error requires reopen/recovery.
        // One source-row update repoints every locator entry in the sealed pack.
        #[cfg(test)]
        if self.seal_failpoint == Some(SealFailpoint::SqliteAfterHead) {
            return Err(CatalogError::Corrupt(
                "test SQLite failure after catalog head",
            ));
        }
        self.index.transaction(|index| {
            // The old locator rows pointed at ACTIVE_FILE; drop them and rebuild
            // from the fresh sealed reader with its new offsets and codecs.
            index.checked(|db| {
                db.execute(
                    "DELETE FROM locator WHERE source_id IN \
                 (SELECT id FROM physical_source WHERE path=?1)",
                    params![ACTIVE_FILE],
                )
            })?;
            index.checked(|db| {
                db.execute(
                    "DELETE FROM physical_source WHERE path=?1",
                    params![ACTIVE_FILE],
                )
            })?;
            if let Some(reader) = self.sealed_readers.get(&sealed.id.0) {
                insert_source_entries(index, &sealed_source, reader.authenticated_entries())?;
            }
            Ok(())
        })?;
        #[cfg(test)]
        let fail_during_retirement = self.seal_failpoint == Some(SealFailpoint::DuringRetirement);
        #[cfg(not(test))]
        let fail_during_retirement = false;
        retire_active(
            &self.session.root,
            &mut self.active,
            self.durability,
            fail_during_retirement,
        )?;
        self.index_active_and_checkpoint()?;
        remove_superseded_catalog(&self.held_catalogs, superseded, self.durability)?;
        self.finish_writer();
        Ok(())
    }

    /// Reads all entries from the active segment and rebuilds them through
    /// `SegmentBuilder`, which applies block compression to small records.
    fn rebuild_active_as_block_compressed(&mut self) -> Result<SealedSegment, CatalogError> {
        let entries = self.active.entries().to_vec();
        let mut builder = SegmentBuilder::in_catalog(Arc::clone(&self.held_segments))?;
        for entry in &entries {
            let (_, payload) = self
                .active
                .lookup_entry_bounded(entry.namespace, entry.digest, usize::MAX)?
                .ok_or(CatalogError::Corrupt(
                    "active segment entry missing during seal rebuild",
                ))?;
            builder.push_prepared(prepare_record(payload.record())?)?;
        }
        Ok(builder.seal()?)
    }

    fn publish_appended_authority(
        &self,
        generation: u64,
        segment: [u8; 32],
        stored_length: u64,
    ) -> Result<[u8; 32], CatalogError> {
        let mut segments = self
            .sealed_sources
            .iter()
            .map(|source| PhysicalSegmentDescriptor {
                generation: source.generation,
                sequence: source.sequence,
                segment: source.segment,
                stored_length: source.stored_length,
            })
            .collect::<Vec<_>>();
        segments.push(PhysicalSegmentDescriptor {
            generation,
            sequence: 0,
            segment,
            stored_length,
        });
        publish_physical_snapshot(
            &self.session.root,
            &self.held_catalogs,
            &PhysicalCatalogSnapshot {
                generation,
                segments,
                content: self.content_generation,
            },
            self.durability,
        )
    }

    /// Returns the complete published physical authority without sealing or
    /// otherwise publishing the active segment. Repack planning is a read-only
    /// preflight; execution binds this exact active state before doing work.
    fn poison_writer(&mut self) {
        self.poisoned = true;
        self.session.set_clean(false);
    }

    fn finish_writer(&mut self) {
        self.poisoned = false;
        self.session.set_clean(true);
    }

    /// Re-establish the selected head's durability before deleting recovered store state.
    pub(super) fn ensure_recovery_authority(&mut self) -> Result<(), CatalogError> {
        self.index.check_status()?;
        if self.poisoned {
            return Err(CatalogError::Corrupt("poisoned catalog writer"));
        }
        if !self.head_flushed {
            flush_recovery_head(&self.session.root, self.durability)?;
            self.head_flushed = true;
        }
        Ok(())
    }

    pub(crate) fn physical_authority(&self) -> Result<CatalogPhysicalAuthority, CatalogError> {
        self.index.check_status()?;
        if self.durability != Durability::Durable || self.bulk.is_some() || self.poisoned {
            return Err(CatalogError::RepackUnsupported);
        }
        Ok(CatalogPhysicalAuthority {
            head: self.generation.zip(self.head),
            content: self.content_generation,
            active: self.active.state(),
        })
    }

    /// Bytes in sealed segments and in the active one, without reading either.
    pub(crate) fn segment_bytes(&self) -> (u64, u64) {
        (self.sealed_bytes, self.active.state().total_length)
    }

    fn push_sealed(&mut self, source: SealedSource) -> Result<(), CatalogError> {
        self.sealed_bytes = self
            .sealed_bytes
            .checked_add(source.stored_length)
            .ok_or(CatalogError::Corrupt("physical byte count overflow"))?;
        self.sealed_sources.push(source);
        Ok(())
    }

    /// The sealed segments, by ID. A segment is immutable, so its records can be read
    /// later one segment at a time without holding the catalog meanwhile; one a
    /// repack replaced is gone then ([`Self::sealed_records`]).
    pub(crate) fn sealed_segment_ids(&mut self) -> Result<Vec<[u8; 32]>, CatalogError> {
        self.load_sealed_readers()?;
        Ok(self.sealed_sources.iter().map(|s| s.segment).collect())
    }

    /// The records of sealed `segment`, or `None` once it is not one of the catalog's.
    pub(crate) fn sealed_records(&self, segment: [u8; 32]) -> Option<Vec<ListedRecord>> {
        let reader = self.sealed_readers.get(&segment)?;
        Some(reader.authenticated_entries().iter().map(listed).collect())
    }

    /// The records the active segment holds.
    pub(crate) fn active_records(&self) -> Vec<ListedRecord> {
        self.active.entries().iter().map(listed).collect()
    }

    pub(crate) fn physical_stats(&mut self) -> Result<(usize, u64, u64), CatalogError> {
        self.load_sealed_readers()?;
        let bytes = self
            .sealed_bytes
            .checked_add(self.active.state().total_length)
            .ok_or(CatalogError::Corrupt("physical byte count overflow"))?;
        let sealed_records = self
            .sealed_readers
            .values()
            .try_fold(0_u64, |sum, reader| {
                let count = u64::try_from(reader.authenticated_entries().len())
                    .map_err(|_| CatalogError::Corrupt("record count overflow"))?;
                sum.checked_add(count)
                    .ok_or(CatalogError::Corrupt("record count overflow"))
            })?;
        let records = sealed_records
            .checked_add(self.active.state().object_count)
            .ok_or(CatalogError::Corrupt("record count overflow"))?;
        let segments = self
            .sealed_sources
            .len()
            .checked_add(usize::from(self.active.state().object_count != 0))
            .ok_or(CatalogError::Corrupt("segment count overflow"))?;
        Ok((segments, bytes, records))
    }

    pub(super) fn settled(&self) -> Option<SettledRoot> {
        self.settled
    }

    pub(super) fn representation_epoch(&self) -> u64 {
        self.representation_epoch
    }

    pub(super) fn advance_representation(&mut self) {
        // One step per repack, collection or retirement: u64 cannot wrap.
        self.representation_epoch += 1;
    }

    pub(crate) fn content_generation(&self) -> PhysicalContentGeneration {
        self.content_generation
    }

    pub(crate) fn packed_content_ids(
        &mut self,
    ) -> Result<Vec<wheat_core::ContentId>, CatalogError> {
        self.load_sealed_readers()?;
        let mut ids = Vec::new();
        for source in &self.sealed_sources {
            let reader = self
                .sealed_readers
                .get(&source.segment)
                .ok_or(CatalogError::Corrupt(
                    "sealed reader missing during inventory",
                ))?;
            ids.extend(
                reader
                    .authenticated_entries()
                    .iter()
                    .filter(|entry| entry.namespace == super::segment::CONTENT_NAMESPACE)
                    .map(|entry| wheat_core::ContentId::from_digest(entry.digest)),
            );
        }
        ids.extend(
            self.active
                .entries()
                .iter()
                .filter(|entry| entry.namespace == super::segment::CONTENT_NAMESPACE)
                .map(|entry| wheat_core::ContentId::from_digest(entry.digest)),
        );
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    pub(super) fn repack_structural(
        &mut self,
        options: CatalogRepackOptions,
        replacement_content: PhysicalContentGeneration,
        // The store supplies this only after authenticating the generation pack.
        // The catalog independently checks that it covers every segment content ID.
        validated_content: Option<ValidatedContentGeneration<'_>>,
        expected_authority: CatalogPhysicalAuthority,
        metadata: MetadataRepackInput<'_>,
    ) -> Result<CatalogRepackReport, CatalogError> {
        if self.durability != Durability::Durable || self.bulk.is_some() || self.poisoned {
            return Err(CatalogError::RepackUnsupported);
        }
        self.prepare_write()?;
        if self.physical_authority()? != expected_authority {
            return Err(CatalogError::RepackStaleAuthority);
        }
        // Capacity admission has happened. Seal now, as the first publication in
        // execution, and continue only if it was the exact active state planned.
        self.seal_active()?;
        self.load_sealed_readers()?;

        let generation_before = self.generation.unwrap_or(0);
        let segments_before = self.sealed_sources.len();
        let physical_bytes_before = self.sealed_sources.iter().try_fold(0_u64, |sum, source| {
            sum.checked_add(source.stored_length)
                .ok_or(CatalogError::Corrupt("physical byte count overflow"))
        })?;
        // Inventory only authenticated keys and source references. Record bodies
        // are read and released one at a time below; a million-record repack must
        // never retain a million Vec payloads.
        let mut inventory = Vec::new();
        for source in &self.sealed_sources {
            let entries = self
                .sealed_readers
                .get(&source.segment)
                .ok_or(CatalogError::Corrupt("sealed reader missing during repack"))?
                .authenticated_entries();
            let next_len = inventory
                .len()
                .checked_add(entries.len())
                .ok_or(CatalogError::Corrupt("inventory count overflow"))?;
            if next_len > options.max_records {
                return Err(CatalogError::RepackInventoryLimit {
                    limit: options.max_records,
                });
            }
            inventory.extend(entries.iter().map(|entry| RepackInventoryEntry {
                source: RecordSource::Segment(source.segment),
                namespace: entry.namespace,
                kind: entry.kind,
                digest: entry.digest,
                logical_length: entry.logical_length,
            }));
        }
        let target = options
            .target_segment_bytes
            .clamp(1, MAX_SEGMENT_PAYLOAD_BYTES);
        // A loose object moves into segments only if it fits one segment on
        // its own; anything larger keeps its loose file.
        let absorbed_loose = metadata
            .loose
            .iter()
            .filter(|record| record.logical_length <= target)
            .map(|record| record.digest)
            .collect::<Vec<_>>();
        if inventory.len().saturating_add(absorbed_loose.len()) > options.max_records {
            return Err(CatalogError::RepackInventoryLimit {
                limit: options.max_records,
            });
        }
        inventory.extend(
            metadata
                .loose
                .iter()
                .filter(|record| record.logical_length <= target)
                .map(|record| RepackInventoryEntry {
                    source: RecordSource::Loose,
                    namespace: METADATA_NAMESPACE,
                    kind: record.kind,
                    digest: record.digest,
                    logical_length: record.logical_length,
                }),
        );
        inventory.sort_unstable_by_key(|record| (record.namespace, record.digest, record.source));
        inventory.dedup_by(|right, left| {
            if (left.namespace, left.digest) != (right.namespace, right.digest) {
                return false;
            }
            if left.kind != right.kind || left.logical_length != right.logical_length {
                return false;
            }
            true
        });
        if inventory
            .windows(2)
            .any(|pair| (pair[0].namespace, pair[0].digest) == (pair[1].namespace, pair[1].digest))
        {
            return Err(CatalogError::Corrupt(
                "duplicate key has conflicting authenticated metadata",
            ));
        }
        // A generation token does not authorize removing CONTENT_NAMESPACE.
        // Only the store can furnish this manifest after a complete pack scan;
        // independently require coverage for every authenticated segment content ID.
        let may_retire_content = if replacement_content == no_content_generation() {
            false
        } else {
            let manifest = validated_content
                .and_then(|capability| capability.manifest_for(replacement_content))
                .ok_or(CatalogError::Corrupt(
                    "content retirement requires a validated generation inventory",
                ))?;
            if manifest.generation != replacement_content.generation {
                return Err(CatalogError::Corrupt(
                    "validated generation inventory names another generation",
                ));
            }
            if inventory
                .iter()
                .filter(|record| record.namespace == super::segment::CONTENT_NAMESPACE)
                .any(|record| {
                    manifest
                        .entries
                        .binary_search_by_key(
                            &wheat_core::ContentId::from_digest(record.digest),
                            |entry| entry.id,
                        )
                        .is_err()
                })
            {
                return Err(CatalogError::Corrupt(
                    "validated generation inventory does not cover segment content",
                ));
            }
            true
        };
        if may_retire_content {
            inventory.retain(|record| record.namespace != super::segment::CONTENT_NAMESPACE);
        }
        let structural_records = inventory.iter().try_fold(0_u64, |count, record| {
            if record.namespace == super::segment::METADATA_NAMESPACE {
                count
                    .checked_add(1)
                    .ok_or(CatalogError::Corrupt("record count overflow"))
            } else {
                Ok(count)
            }
        })?;

        let next_generation = generation_before
            .checked_add(1)
            .ok_or(CatalogError::Corrupt("generation overflow"))?;
        let (order, planned_bases) = delta_layout(&inventory, metadata.bases)?;
        let mut is_base = vec![false; inventory.len()];
        for base in planned_bases.iter().flatten() {
            is_base[*base] = true;
        }
        let mut replacements = Vec::new();
        let mut source_body_reads = 0u64;
        let mut max_resident_bodies = 0u64;
        let mut delta_records = 0u64;
        let mut max_delta_depth = 0u8;
        let mut builder = SegmentBuilder::in_catalog(Arc::clone(&self.held_segments))?;
        let mut builder_is_empty = true;
        // The previously written record's body, kept only when a planned
        // delta uses it as a base. In base-first layout that delta usually
        // comes next, so a base is rarely read twice.
        let mut previous: Option<([u8; 32], VerifiedPayload)> = None;
        for index in order {
            let record = inventory[index];
            let body = self.read_repack_body(record, metadata.read_loose)?;
            source_body_reads = source_body_reads
                .checked_add(1)
                .ok_or(CatalogError::Corrupt("source body read count overflow"))?;
            let logical = body.record();
            let whole = prepare_record(logical)?;
            let mut resident = if previous.is_some() { 2 } else { 1 };
            // A planned base is usable only while it is in the open segment
            // with room for one more link.
            let usable_base = planned_bases[index].filter(|base| {
                builder
                    .metadata_depth(inventory[*base].digest)
                    .is_some_and(|depth| depth < wheat_core::SEGMENT_MAX_DELTA_DEPTH)
            });
            let mut delta = None;
            if let Some(base) = usable_base {
                let base = inventory[base];
                let base_bytes = match &previous {
                    Some((digest, body)) if *digest == base.digest => Cow::Borrowed(body.bytes()),
                    _ => {
                        source_body_reads = source_body_reads
                            .checked_add(1)
                            .ok_or(CatalogError::Corrupt("source body read count overflow"))?;
                        resident += 1;
                        Cow::Owned(
                            self.read_repack_body(base, metadata.read_loose)?
                                .into_bytes(),
                        )
                    }
                };
                delta = prepare_delta_record(logical, base.digest, &base_bytes)?
                    .filter(|delta| delta.physical_cost() < whole.stored_length());
            }
            max_resident_bodies = max_resident_bodies.max(resident);
            let cost = delta
                .as_ref()
                .map_or(whole.stored_length(), |delta| delta.physical_cost());
            if !builder_is_empty
                && builder
                    .projected_payload_bytes()
                    .checked_add(cost)
                    .is_none_or(|bytes| bytes > target)
            {
                // The chain is cut here: this record's base stays behind in
                // the sealed segment, so it starts the next one whole.
                replacements.push(builder.seal()?);
                builder = SegmentBuilder::in_catalog(Arc::clone(&self.held_segments))?;
                delta = None;
            }
            match delta {
                Some(delta) => {
                    max_delta_depth = max_delta_depth.max(builder.push_delta(delta)?);
                    delta_records += 1;
                }
                None => builder.push_prepared(whole)?,
            }
            builder_is_empty = false;
            previous = is_base[index].then_some((record.digest, body));
        }
        if !builder_is_empty {
            replacements.push(builder.seal()?);
        }

        let proposed_ids = replacements
            .iter()
            .map(|segment| segment.id.0)
            .collect::<Vec<_>>();
        let current_ids = self
            .sealed_sources
            .iter()
            .map(|source| source.segment)
            .collect::<Vec<_>>();
        if proposed_ids == current_ids && replacement_content == self.content_generation {
            return Ok(CatalogRepackReport {
                no_op: true,
                generation_before,
                generation_after: generation_before,
                segments_before,
                segments_after: segments_before,
                physical_bytes_before,
                physical_bytes_after: physical_bytes_before,
                structural_records,
                source_body_reads: 0,
                max_resident_bodies: 0,
                bytes_written: 0,
                bytes_retired: 0,
                // The proposal equals the current segments, so its layout
                // statistics describe them too.
                delta_records,
                max_delta_depth,
                absorbed_loose,
            });
        }

        self.poison_writer();
        let mut descriptors = Vec::with_capacity(replacements.len());
        let mut new_sources = Vec::with_capacity(replacements.len());
        let mut new_readers = HashMap::with_capacity(replacements.len());
        let mut physical_bytes_after = 0_u64;
        for (sequence, replacement) in replacements.into_iter().enumerate() {
            let sequence = u64::try_from(sequence)
                .map_err(|_| CatalogError::Corrupt("segment sequence overflow"))?;
            let name = format!(
                "{next_generation}-{sequence}-{}{}",
                hex(&replacement.id.0),
                SEGMENT_SUFFIX
            );
            let file = replacement
                .file
                .install(OsStr::new(&name), self.durability, false)?;
            let reader = SegmentReader::open(file)?;
            if reader.id() != replacement.id {
                return Err(CatalogError::Corrupt("replacement segment identity"));
            }
            physical_bytes_after = physical_bytes_after
                .checked_add(replacement.metadata.total_length)
                .ok_or(CatalogError::Corrupt("physical byte count overflow"))?;
            descriptors.push(PhysicalSegmentDescriptor {
                generation: next_generation,
                sequence,
                segment: replacement.id.0,
                stored_length: replacement.metadata.total_length,
            });
            new_sources.push(SealedSource {
                path: format!("segments/{name}"),
                generation: next_generation,
                sequence,
                segment: replacement.id.0,
                stored_length: replacement.metadata.total_length,
            });
            new_readers.insert(replacement.id.0, reader);
        }
        if self.durability == Durability::Durable {
            self.held_segments.sync()?;
        }
        let snapshot = PhysicalCatalogSnapshot {
            generation: next_generation,
            segments: descriptors,
            content: replacement_content,
        };
        let digest = publish_physical_snapshot(
            &self.session.root,
            &self.held_catalogs,
            &snapshot,
            self.durability,
        )?;
        write_repack_intent(
            &self.session.root,
            self.generation.zip(self.head),
            (next_generation, digest),
            self.durability,
        )?;
        #[cfg(test)]
        if self.repack_failpoint == Some(RepackFailpoint::AfterIntent) {
            return Err(CatalogError::Corrupt("test failure after repack intent"));
        }
        write_catalog_head(
            &self.session.root,
            Some((next_generation, digest)),
            self.durability,
        )?;
        #[cfg(test)]
        if self.repack_failpoint == Some(RepackFailpoint::AfterHead) {
            return Err(CatalogError::Corrupt("test failure after repack head"));
        }

        self.generation = Some(next_generation);
        self.head = Some(digest);
        self.content_generation = replacement_content;
        self.sealed_readers = new_readers;
        self.sealed_bytes = stored_length_sum(&new_sources)?;
        self.advance_representation();
        let old_sources = std::mem::replace(&mut self.sealed_sources, new_sources);
        self.rebuild_index()?;
        for source in old_sources {
            match self.held_segments.unlink(source.leaf()) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        if self.durability == Durability::Durable {
            self.held_segments.sync()?;
        }
        remove_unreachable_publications(
            &self.held_segments,
            &self.held_catalogs,
            self.generation.zip(self.head),
            Some(&snapshot),
            self.durability,
            &mut || Ok(()), // write_catalog_head already completed the barrier.
        )?;
        remove_durable_file(
            &self.session.root,
            OsStr::new(REPACK_INTENT_FILE),
            self.durability,
        )?;
        self.finish_writer();
        Ok(CatalogRepackReport {
            no_op: false,
            generation_before,
            generation_after: next_generation,
            segments_before,
            segments_after: self.sealed_sources.len(),
            physical_bytes_before,
            physical_bytes_after,
            structural_records,
            source_body_reads,
            max_resident_bodies,
            bytes_written: physical_bytes_after,
            bytes_retired: physical_bytes_before,
            delta_records,
            max_delta_depth,
            absorbed_loose,
        })
    }

    /// Reads one inventory record's verified logical bytes from its source.
    fn read_repack_body(
        &mut self,
        record: RepackInventoryEntry,
        read_loose: &mut dyn FnMut([u8; 32]) -> Result<Vec<u8>, CatalogError>,
    ) -> Result<VerifiedPayload, CatalogError> {
        match record.source {
            RecordSource::Segment(segment) => {
                let reader = self
                    .sealed_readers
                    .get_mut(&segment)
                    .ok_or(CatalogError::Corrupt("repack source reader missing"))?;
                let (_, payload) = reader
                    .lookup_entry_bounded(record.namespace, record.digest, usize::MAX)?
                    .ok_or(CatalogError::Corrupt(
                        "authenticated inventory entry missing",
                    ))?;
                reader.clear_block_cache();
                Ok(payload)
            }
            RecordSource::Loose => {
                let bytes = read_loose(record.digest)?;
                if bytes.len() as u64 != record.logical_length {
                    return Err(CatalogError::Corrupt(
                        "loose metadata changed since planning",
                    ));
                }
                // The loose reader checked the object's identity; this also checks it
                // is the kind the inventory recorded.
                Ok(verify_payload(
                    record.namespace,
                    record.kind,
                    record.digest,
                    bytes,
                )?)
            }
        }
    }

    fn rebuild_index(&mut self) -> Result<(), CatalogError> {
        self.load_sealed_readers()?;
        let catalog_head = self.generation.zip(self.head);
        let locator_rows = self.index.transaction(|index| {
            index.checked(|db| db.execute("DELETE FROM locator", []))?;
            index.checked(|db| db.execute("DELETE FROM physical_source", []))?;
            for source in &self.sealed_sources {
                let reader =
                    self.sealed_readers
                        .get(&source.segment)
                        .ok_or(CatalogError::Corrupt(
                            "sealed descriptor lacks cached reader",
                        ))?;
                insert_source_entries(index, &source.path, reader.authenticated_entries())?;
            }
            insert_source_entries(index, ACTIVE_FILE, self.active.entries())?;
            if self.durability != Durability::Durable {
                // Deferred loose rows might not survive a crash; open lists the directories again.
                index.checked(|db| {
                    db.execute(
                        "UPDATE checkpoint SET loose_recorded=0 WHERE singleton=1",
                        [],
                    )
                })?;
            }
            let locator_rows = index
                .checked(locator_count)
                .map_err(CatalogError::from)
                .and_then(u64_value)?;
            write_checkpoint(index, catalog_head, self.active.state(), locator_rows)?;
            Ok(locator_rows)
        })?;
        self.locator_rows = locator_rows;
        Ok(())
    }

    fn index_active_and_checkpoint(&mut self) -> Result<(), CatalogError> {
        self.index.transaction(|index| {
            insert_source_entries(index, ACTIVE_FILE, self.active.entries())?;
            write_checkpoint(
                index,
                self.generation.zip(self.head),
                self.active.state(),
                self.locator_rows,
            )
        })
    }

    /// Closes the derived SQLite index explicitly before releasing the packed-store lock.
    ///
    /// `rusqlite::Connection` can report errors while closing (for example, from unfinished
    /// statements), which its `Drop` implementation cannot surface.
    pub(crate) fn close(mut self) -> Result<(), CatalogError> {
        #[cfg(test)]
        if self.close_failpoint == Some(CloseFailpoint::BeforeFinalize) {
            return Err(CatalogError::Corrupt(
                "test failure before deferred bulk finalization",
            ));
        }
        self.check_abandoned_loose()?;
        if self.append_pending.is_some() || self.index.wal_budget_pending() {
            self.index.check_status()?;
            self.resume_append()?;
        }
        self.finalize_bulk()?;
        let Self {
            held_catalogs: _,
            held_segments: _,
            settled: _,
            _lock,
            index,
            append_index,
            append_in_flight: _,
            append_pending: _,
            loose_admissions: _,
            generation: _,
            head: _,
            content_generation: _,
            representation_epoch: _,
            sealed_sources: _,
            sealed_bytes: _,
            sealed_readers: _,
            active,
            bulk: _,
            durability: _,
            active_target_bytes: _,
            max_segment_entries: _,
            max_segment_payload_bytes: _,
            locator_rows: _,
            head_flushed: _,
            poisoned: _,
            trace: _,
            #[cfg(test)]
                prepare_write_calls: _,
            #[cfg(test)]
                sealed_authentications: _,
            #[cfg(test)]
                seal_failpoint: _,
            #[cfg(test)]
                append_failpoint: _,
            #[cfg(test)]
                append_pause: _,
            #[cfg(test)]
                deferred_failpoint: _,
            #[cfg(test)]
                close_failpoint: _,
            #[cfg(test)]
                repack_failpoint: _,
            ancestors_pending: _,
            session,
        } = self;

        // `index` closes last: the last connection to close folds the write-ahead
        // log into the database.
        let append_closed = append_index.map_or(Ok(()), LocatorConnection::close);
        let index_closed = index.close();
        let closed = append_closed.and(index_closed);
        drop(session);
        drop(active);
        drop(_lock);
        closed
    }

    fn recount_locator_rows(&self) -> Result<u64, CatalogError> {
        if let Some(trace) = &self.trace {
            trace.locator_recount();
        }
        let started = Instant::now();
        let count = self
            .index
            .checked(locator_count)
            .map_err(CatalogError::from)
            .and_then(u64_value);
        if let Some(trace) = &self.trace {
            trace.locator_recount_duration(started.elapsed());
        }
        count
    }

    fn hold_cold_sealed(&self, source: &SealedSource) -> Result<ColdSealed, CatalogError> {
        let file = self.held_segments.read_file(source.leaf())?;
        if file.metadata()?.len() != source.stored_length {
            return Err(CatalogError::Corrupt("authoritative source length"));
        }
        Ok(ColdSealed {
            source: source.clone(),
            file,
        })
    }

    fn load_sealed_readers(&mut self) -> Result<(), CatalogError> {
        for source in &self.sealed_sources {
            if self.sealed_readers.contains_key(&source.segment) {
                continue;
            }
            let file = self.held_segments.read_file(source.leaf())?;
            if file.metadata()?.len() != source.stored_length {
                return Err(CatalogError::Corrupt("authoritative source length"));
            }
            let reader = SegmentReader::open(file)?;
            if reader.id().0 != source.segment {
                return Err(CatalogError::Corrupt(
                    "segment identity disagrees with catalog",
                ));
            }
            self.sealed_readers.insert(source.segment, reader);
            #[cfg(test)]
            {
                self.sealed_authentications += 1;
            }
        }
        Ok(())
    }

    fn read_checkpoint(&self) -> Result<Option<CatalogCheckpoint>, CatalogError> {
        read_locator_checkpoint(&self.index).map(|(checkpoint, _)| checkpoint)
    }
}

fn read_locator_checkpoint(
    index: &LocatorConnection,
) -> Result<(Option<CatalogCheckpoint>, bool), CatalogError> {
    type RawCheckpoint = (
        Option<i64>,
        Option<Vec<u8>>,
        Option<i64>,
        Option<Vec<u8>>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        i64,
        i64,
    );
    let row: RawCheckpoint = index.checked(|db| {
        db.query_row(
            "SELECT catalog_generation,catalog_digest,active_generation,active_id,\
             active_object_count,active_payload_bytes,active_total_length,locator_count,\
             loose_recorded FROM checkpoint WHERE singleton=1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
    })?;
    let loose_recorded = match row.8 {
        0 => false,
        1 => true,
        _ => return Err(CatalogError::Corrupt("locator loose_recorded checkpoint")),
    };
    let (generation, id, object_count, payload_bytes, total_length) =
        match (row.2, row.3, row.4, row.5, row.6) {
            (
                Some(generation),
                Some(id),
                Some(object_count),
                Some(payload_bytes),
                Some(total_length),
            ) => (generation, id, object_count, payload_bytes, total_length),
            (None, None, None, None, None) if row.0.is_none() && row.1.is_none() && row.7 == 0 => {
                return Ok((None, loose_recorded));
            }
            _ => return Err(CatalogError::Corrupt("locator active checkpoint")),
        };
    let catalog = match (row.0, row.1) {
        (None, None) => None,
        (Some(generation), Some(digest)) => Some((u64_value(generation)?, digest32(digest)?)),
        _ => return Err(CatalogError::Corrupt("locator catalog checkpoint")),
    };
    let active = ActivePublishedState {
        generation: u64_value(generation)?,
        id: SegmentId(digest32(id)?),
        object_count: u64_value(object_count)?,
        payload_bytes: u64_value(payload_bytes)?,
        total_length: u64_value(total_length)?,
    };
    Ok((Some((catalog, active, u64_value(row.7)?)), loose_recorded))
}

#[cfg(target_os = "macos")]
fn missing_locator_error(root: &PrivateDirectory) -> io::Result<CatalogError> {
    for sidecar in &LOCATOR_FILES[1..] {
        if root.has_private_file(OsStr::new(sidecar))? {
            return Ok(CatalogError::Corrupt(
                "locator database missing with sidecar",
            ));
        }
    }
    Ok(CatalogError::Corrupt(
        "established locator database missing",
    ))
}

/// Orders `inventory` (sorted by key) so every planned delta base precedes its
/// dependents, and returns each record's planned base as an inventory index.
///
/// A base counts only when both records are metadata in this inventory. The
/// order is a depth-first walk from every record without a planned base, in
/// key order, visiting dependents in key order. A record whose base chain
/// cycles is reached from no such root; the first unvisited cycle member in key
/// order becomes a root instead and is written whole because its base has not
/// been written yet. Everything here depends only on the inventory and the
/// plan, so an unchanged store lays out identically and repack stays a no-op.
///
/// Dependents are kept in one flat CSR table rather than a list per base.
fn delta_layout(
    inventory: &[RepackInventoryEntry],
    bases: &BTreeMap<[u8; 32], [u8; 32]>,
) -> Result<(Vec<usize>, Vec<Option<usize>>), CatalogError> {
    let position = |digest: [u8; 32]| {
        inventory
            .binary_search_by_key(&(METADATA_NAMESPACE, digest), |record| {
                (record.namespace, record.digest)
            })
            .ok()
    };
    let planned = inventory
        .iter()
        .enumerate()
        .map(|(index, record)| {
            if record.namespace != METADATA_NAMESPACE {
                return None;
            }
            bases
                .get(&record.digest)
                .and_then(|base| position(*base))
                .filter(|base| *base != index)
        })
        .collect::<Vec<_>>();

    // CSR: dependents of base `b` are `targets[offsets[b]..offsets[b + 1]]`,
    // already in key order because targets are pushed in index order.
    let mut offsets = vec![0_usize; inventory.len() + 1];
    for base in planned.iter().flatten() {
        offsets[*base + 1] += 1;
    }
    for index in 0..inventory.len() {
        offsets[index + 1] += offsets[index];
    }
    let mut fill = offsets.clone();
    let mut targets = vec![0_usize; offsets[inventory.len()]];
    for (target, base) in planned.iter().enumerate() {
        if let Some(base) = base {
            targets[fill[*base]] = target;
            fill[*base] += 1;
        }
    }

    let mut order = Vec::with_capacity(inventory.len());
    let mut visited = vec![false; inventory.len()];
    let mut stack = Vec::new();
    let roots = (0..inventory.len())
        .filter(|index| planned[*index].is_none())
        .chain(0..inventory.len());
    for root in roots {
        if visited[root] {
            continue;
        }
        stack.push(root);
        while let Some(index) = stack.pop() {
            if visited[index] {
                continue;
            }
            visited[index] = true;
            order.push(index);
            // Reverse so the smallest dependent is visited first.
            stack.extend(
                targets[offsets[index]..offsets[index + 1]]
                    .iter()
                    .rev()
                    .filter(|target| !visited[**target]),
            );
        }
    }
    if order.len() != inventory.len() {
        return Err(CatalogError::Corrupt("delta layout lost a record"));
    }
    Ok((order, planned))
}

/// Opens the active segment at its newest verified frame, dropping an append a
/// crash interrupted, or creates it.
fn recover_active(
    root: &Arc<PrivateDirectory>,
    durability: Durability,
    unclean: bool,
) -> Result<ActiveSegment, CatalogError> {
    let name = OsStr::new(ACTIVE_FILE);
    match ActiveSegment::recover_in(Arc::clone(root), name.to_owned()) {
        Ok((active, torn)) => {
            if torn {
                catalog_recovery_cut("active-truncated");
            }
            if durability == Durability::Durable && unclean {
                // A prior open may have created or replaced this log and
                // crashed before syncing the name, even if it parses now.
                root.sync()?;
            }
            if torn || unclean {
                active.sync(durability)?;
            }
            return Ok(active);
        }
        Err(ActiveError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
        // Only the first creation writes this path in place: retirement renames
        // a synced log over it. No append can have followed an unfinished header.
        Err(ActiveError::Unwritten) => {
            root.unlink(name)?;
            catalog_recovery_cut("active-unwritten-unlinked");
        }
        Err(error) => return Err(error.into()),
    }
    let active = ActiveSegment::create_in(Arc::clone(root), name.to_owned(), 0)?;
    catalog_recovery_cut("active-created");
    if durability == Durability::Durable {
        root.sync()?;
    }
    active.sync(durability)?;
    Ok(active)
}

/// Whether the newest published segment already holds every record of the
/// active log: a seal published it, and the crash came before the log was
/// retired. Kept, the log would be sealed a second time into a segment of
/// duplicates.
///
/// Records are content-addressed, so equal keys are equal records, and a log
/// whose keys a published segment holds has nothing left to seal, whichever
/// publication wrote that segment. The footer's count rules out the usual case,
/// a log appended to since its seal, before the segment is read and
/// authenticated.
fn active_was_sealed(
    segments: &PrivateDirectory,
    authority: Option<&PhysicalCatalogSnapshot>,
    active: &ActiveSegment,
) -> Result<bool, CatalogError> {
    let object_count = active.state().object_count;
    let Some(snapshot) = authority.filter(|_| object_count > 0) else {
        return Ok(false);
    };
    let Some(newest) = snapshot
        .segments
        .iter()
        .find(|item| item.generation == snapshot.generation && item.sequence == 0)
    else {
        return Ok(false);
    };
    let name = sealed_segment_name(newest.generation, newest.sequence, &newest.segment);
    let mut file = segments.read_file(OsStr::new(&name))?;
    if claimed_object_count(&mut file)? != object_count {
        return Ok(false);
    }
    let reader = SegmentReader::open(file)?;
    if reader.id().0 != newest.segment {
        return Err(CatalogError::Corrupt(
            "segment identity disagrees with catalog",
        ));
    }
    Ok(same_segment_keys(
        reader.authenticated_entries(),
        active.entries(),
    ))
}

fn same_segment_keys(sealed: &[SegmentIndexEntry], active: &[SegmentIndexEntry]) -> bool {
    sealed.len() == active.len()
        && sealed.iter().zip(active).all(|(sealed, logged)| {
            (sealed.namespace, sealed.digest) == (logged.namespace, logged.digest)
        })
}

/// The block-compressed replacement need not equal the active segment's byte
/// identity; publication authenticated the replacement before this step.
fn retire_active(
    root: &Arc<PrivateDirectory>,
    active: &mut ActiveSegment,
    durability: Durability,
    fail_before_rename: bool,
) -> Result<(), CatalogError> {
    let next_generation = active
        .state()
        .generation
        .checked_add(1)
        .ok_or(CatalogError::Corrupt("active generation overflow"))?;
    let temporary = OsStr::new(NEXT_ACTIVE_FILE);
    match root.unlink(temporary) {
        Ok(()) => catalog_recovery_cut("active-retirement-temp-unlinked"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut replacement =
        ActiveSegment::create_in(Arc::clone(root), temporary.to_owned(), next_generation)?;
    catalog_recovery_cut("active-retirement-temp-created");
    replacement.sync(durability)?;
    catalog_recovery_cut("active-retirement-temp-synced");
    if fail_before_rename {
        return Err(CatalogError::Corrupt(
            "test failure during active retirement",
        ));
    }
    let name = OsStr::new(ACTIVE_FILE);
    root.replace(temporary, name)?;
    catalog_recovery_cut("active-retirement-replaced");
    replacement.renamed(name);
    if durability == Durability::Durable {
        root.sync()?;
        #[cfg(target_os = "macos")]
        replacement.sync(durability)?;
    }
    *active = replacement;
    Ok(())
}

fn stored_length_sum(sources: &[SealedSource]) -> Result<u64, CatalogError> {
    sources.iter().try_fold(0_u64, |sum, source| {
        sum.checked_add(source.stored_length)
            .ok_or(CatalogError::Corrupt("physical byte count overflow"))
    })
}

/// Whether `name` is one `tempfile` gives a temporary file: `.tmp` and six letters
/// or digits. Seals, repacks and catalog and head publishes write through such files
/// and rename them into place, so one left behind is a crashed write's.
pub(super) fn is_temporary_file_name(name: &str) -> bool {
    name.strip_prefix(".tmp").is_some_and(|rest| {
        rest.len() == 6 && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// The writer lock excludes live writers. Use just one flat scan per directory,
/// and sync the held directory only if something was removed.
fn remove_interrupted_writes(
    directory: &PrivateDirectory,
    segments: bool,
    durability: Durability,
) -> Result<(), CatalogError> {
    let mut removed = false;
    directory.names(|name, _, regular| {
        if regular
            && name.to_str().is_some_and(|name| {
                is_temporary_file_name(name)
                    || if segments {
                        name.strip_prefix(BULK_FILE_PREFIX)
                            .and_then(|name| name.strip_suffix(".segment"))
                            .is_some_and(|generation| {
                                generation.parse::<u64>().is_ok()
                                    && generation.bytes().all(|byte| byte.is_ascii_digit())
                                    && (generation == "0" || !generation.starts_with('0'))
                            })
                    } else {
                        name == NEXT_ACTIVE_FILE
                    }
            })
        {
            directory.unlink(name)?;
            removed = true;
        }
        Ok(())
    })?;
    if removed && durability == Durability::Durable {
        directory.sync()?;
    }
    Ok(())
}

/// Removes only authenticated immutable publications whose canonical names are
/// absent from the already-validated authoritative snapshot. Unknown,
/// non-canonical, and malformed entries are deliberately preserved.
fn remove_unreachable_publications(
    segments: &PrivateDirectory,
    catalogs: &PrivateDirectory,
    head: CatalogHead,
    authority: Option<&PhysicalCatalogSnapshot>,
    durability: Durability,
    before_retiring: &mut impl FnMut() -> io::Result<()>,
) -> Result<(), CatalogError> {
    remove_unreachable_catalogs(catalogs, head, durability, before_retiring)?;
    remove_unreachable_segments(segments, authority, durability, before_retiring)
}

/// Removes authenticated catalog snapshots `head` does not name.
fn remove_unreachable_catalogs(
    catalogs: &PrivateDirectory,
    head: CatalogHead,
    durability: Durability,
    before_retiring: &mut impl FnMut() -> io::Result<()>,
) -> Result<(), CatalogError> {
    let mut removed = false;
    let mut encoded = Vec::new();
    catalogs.names(|leaf, _, regular| {
        let Some((generation, digest)) = leaf
            .to_str()
            .filter(|_| regular)
            .and_then(|name| parse_canonical_publication_name(name, CATALOG_SUFFIX))
        else {
            return Ok(());
        };
        if head == Some((generation, digest)) {
            return Ok(());
        }
        encoded.clear();
        catalogs
            .read_file(leaf)?
            .take(MAX_SNAPSHOT_BYTES + 1)
            .read_to_end(&mut encoded)?;
        if encoded.len() as u64 <= MAX_SNAPSHOT_BYTES
            && blake3::hash(&encoded).as_bytes() == &digest
            && decode_physical_catalog_snapshot(&encoded).map(|snapshot| snapshot.generation)
                == Ok(generation)
        {
            before_retiring()?;
            catalogs.unlink(leaf)?;
            removed = true;
        }
        Ok(())
    })?;
    if removed && durability == Durability::Durable {
        catalogs.sync()?;
    }
    Ok(())
}

/// Removes authenticated segment files `authority` does not list.
fn remove_unreachable_segments(
    segments: &PrivateDirectory,
    authority: Option<&PhysicalCatalogSnapshot>,
    durability: Durability,
    before_retiring: &mut impl FnMut() -> io::Result<()>,
) -> Result<(), CatalogError> {
    let reachable: HashSet<_> = authority
        .into_iter()
        .flat_map(|snapshot| &snapshot.segments)
        .map(|source| (source.generation, source.sequence, source.segment))
        .collect();
    let mut removed = false;
    segments.names(|leaf, _, regular| {
        let Some(key) = leaf
            .to_str()
            .filter(|_| regular)
            .and_then(parse_canonical_segment_name)
        else {
            return Ok(());
        };
        if reachable.contains(&key) {
            return Ok(());
        }
        let Ok(file) = segments.read_file(leaf) else {
            return Ok(());
        };
        if SegmentReader::open(file).is_ok_and(|reader| reader.id().0 == key.2) {
            before_retiring()?;
            segments.unlink(leaf)?;
            removed = true;
        }
        Ok(())
    })?;
    if removed && durability == Durability::Durable {
        segments.sync()?;
    }
    Ok(())
}

/// Parses `{generation}-{hex}{suffix}` (catalog and manifest publications).
fn parse_canonical_publication_name(name: &str, suffix: &str) -> Option<(u64, [u8; 32])> {
    let (generation_text, digest_text) = name.strip_suffix(suffix)?.split_once('-')?;
    Some((
        parse_canonical_decimal(generation_text)?,
        parse_lower_hex_digest(digest_text)?,
    ))
}

/// Parses `{generation}-{sequence}-{hex}.segment`, the only sealed-segment name.
fn parse_canonical_segment_name(name: &str) -> Option<(u64, u64, [u8; 32])> {
    let (generation_text, rest) = name.strip_suffix(SEGMENT_SUFFIX)?.split_once('-')?;
    let (sequence_text, digest_text) = rest.split_once('-')?;
    Some((
        parse_canonical_decimal(generation_text)?,
        parse_canonical_decimal(sequence_text)?,
        parse_lower_hex_digest(digest_text)?,
    ))
}

fn parse_canonical_decimal(text: &str) -> Option<u64> {
    if text.is_empty()
        || (text.len() > 1 && text.starts_with('0'))
        || !text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    text.parse().ok()
}

fn parse_lower_hex_digest(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let nibble = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let mut digest = [0; 32];
    for (index, &[high, low]) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        digest[index] = nibble(high)? << 4 | nibble(low)?;
    }
    Some(digest)
}

fn insert_source_entries(
    index: &LocatorConnection,
    source: &str,
    entries: &[SegmentIndexEntry],
) -> Result<(), CatalogError> {
    index.checked(|db| {
        db.execute(
            "INSERT INTO physical_source(path) VALUES(?1) ON CONFLICT(path) DO NOTHING",
            [source],
        )
    })?;
    let source_id: i64 = index.checked(|db| {
        db.query_row(
            "SELECT id FROM physical_source WHERE path=?1",
            [source],
            |row| row.get(0),
        )
    })?;
    index.checked(|db| {
        let mut insert = db.prepare_cached(
            "INSERT INTO locator(namespace,digest,kind,offset,codec,stored_length,logical_length,source_id) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(namespace,digest) DO UPDATE SET \
             kind=excluded.kind,offset=excluded.offset,codec=excluded.codec,\
             stored_length=excluded.stored_length,logical_length=excluded.logical_length,\
             source_id=excluded.source_id",
        )?;
        for entry in entries {
            insert.execute(params![entry.namespace, entry.digest.as_slice(), entry.kind, entry.offset,
                entry.codec, entry.stored_length, entry.logical_length, source_id])?;
        }
        Ok(())
    })?;
    Ok(())
}

/// Adds the locator rows of an append's new entries and moves the checkpoint to
/// the active segment's new `state`. Returns the new row count.
fn index_appended_entries(
    index: &LocatorConnection,
    entries: &[SegmentIndexEntry],
    catalog_head: CatalogHead,
    state: ActivePublishedState,
    locator_rows: u64,
) -> Result<u64, CatalogError> {
    let locator_rows = u64::try_from(entries.len())
        .ok()
        .and_then(|added| locator_rows.checked_add(added))
        .ok_or(CatalogError::Corrupt("locator count overflow"))?;
    index.transaction(|index| {
        insert_source_entries(index, ACTIVE_FILE, entries)?;
        write_checkpoint(index, catalog_head, state, locator_rows)?;
        Ok(locator_rows)
    })
}

fn locator_count(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row("SELECT count(*) FROM locator", [], |row| row.get(0))
}

fn write_checkpoint(
    index: &LocatorConnection,
    catalog: Option<(u64, [u8; 32])>,
    active: ActivePublishedState,
    locator_rows: u64,
) -> Result<(), CatalogError> {
    let (catalog_generation, digest) = match catalog {
        Some((generation, digest)) => (Some(i64_value(generation)?), Some(digest)),
        None => (None, None),
    };
    let locator_count = i64_value(locator_rows)?;
    let generation = i64_value(active.generation)?;
    let object_count = i64_value(active.object_count)?;
    let payload_bytes = i64_value(active.payload_bytes)?;
    let total_length = i64_value(active.total_length)?;
    index.checked(|db| {
        db.execute(
            "UPDATE checkpoint SET catalog_generation=?1,catalog_digest=?2,active_generation=?3,\
         active_id=?4,active_object_count=?5,active_payload_bytes=?6,active_total_length=?7,\
         locator_count=?8 WHERE singleton=1",
            params![
                catalog_generation,
                digest.as_ref().map(|value| value.as_slice()),
                generation,
                active.id.0.as_slice(),
                object_count,
                payload_bytes,
                total_length,
                locator_count,
            ],
        )
    })?;
    Ok(())
}

/// Each appended snapshot lists every sealed segment, so keeping superseded
/// snapshots until the next open would cost O(seals x segments) disk. Called
/// only after the new head is durable; a crash before this point leaves the
/// old snapshot for open-time cleanup of unreachable publications.
fn remove_superseded_catalog(
    catalogs: &PrivateDirectory,
    superseded: CatalogHead,
    durability: Durability,
) -> Result<(), CatalogError> {
    let Some((generation, digest)) = superseded else {
        return Ok(());
    };
    let name = catalog_snapshot_name(generation, &digest);
    remove_durable_file(catalogs, OsStr::new(&name), durability)
}

fn publish_physical_snapshot(
    root: &PrivateDirectory,
    catalogs: &PrivateDirectory,
    snapshot: &PhysicalCatalogSnapshot,
    durability: Durability,
) -> Result<[u8; 32], CatalogError> {
    let encoded = encode_physical_catalog_snapshot(snapshot)?;
    publish_catalog_bytes(root, catalogs, snapshot.generation, &encoded, durability)
}

fn publish_catalog_bytes(
    root: &PrivateDirectory,
    catalogs: &PrivateDirectory,
    generation: u64,
    encoded: &[u8],
    durability: Durability,
) -> Result<[u8; 32], CatalogError> {
    let digest = *blake3::hash(encoded).as_bytes();
    let name = catalog_snapshot_name(generation, &digest);
    let name = OsStr::new(&name);
    with_catalog_temporary(root, encoded, durability, |temporary| {
        match root.install_into(temporary, catalogs, name) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let mut existing = catalogs.read_file(name)?;
                let mut scratch = [0; 8192];
                for expected in encoded.chunks(scratch.len()) {
                    let actual = &mut scratch[..expected.len()];
                    if let Err(error) = existing.read_exact(actual) {
                        if error.kind() != io::ErrorKind::UnexpectedEof {
                            return Err(error.into());
                        }
                        return Err(CatalogError::Corrupt("conflicting catalog retry"));
                    }
                    if actual != expected {
                        return Err(CatalogError::Corrupt("conflicting catalog retry"));
                    }
                }
                if existing.read(&mut scratch[..1])? != 0 {
                    return Err(CatalogError::Corrupt("conflicting catalog retry"));
                }
                root.unlink(temporary)?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    })?;
    if durability == Durability::Durable {
        catalogs.sync()?;
    }
    Ok(digest)
}

fn read_catalog_head(root: &PrivateDirectory) -> Result<CatalogHead, CatalogError> {
    // A head contains a single optional generation/digest reference. Use
    // bounded stack scratch on the normal open path.
    let mut bytes = [0; 4097];
    let mut input = root.read_file(OsStr::new(CATALOG_HEAD_FILE))?;
    let mut length = 0;
    while length < bytes.len() {
        match input.read(&mut bytes[length..]) {
            Ok(0) => break,
            Ok(count) => length += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    if length == bytes.len() {
        return Err(CatalogError::Corrupt("oversized catalog head"));
    }
    Ok(decode_physical_catalog_head(&bytes[..length])?.map(catalog_head_pair))
}

fn write_catalog_head(
    root: &PrivateDirectory,
    head: CatalogHead,
    durability: Durability,
) -> Result<(), CatalogError> {
    let encoded = encode_physical_catalog_head(head.map(catalog_ref))?;
    atomic_write(root, OsStr::new(CATALOG_HEAD_FILE), &encoded, durability)
}

fn catalog_ref((generation, digest): (u64, [u8; 32])) -> PhysicalCatalogRef {
    PhysicalCatalogRef { generation, digest }
}

fn catalog_head_pair(head: PhysicalCatalogRef) -> (u64, [u8; 32]) {
    (head.generation, head.digest)
}

/// Reads the snapshot named by the durable head. `None` means a store that
/// has not sealed anything yet: no segments and no content generation.
fn read_catalog_authority(
    directory: &PrivateDirectory,
    head: CatalogHead,
) -> Result<Option<PhysicalCatalogSnapshot>, CatalogError> {
    let Some((generation, digest)) = head else {
        return Ok(None);
    };
    let encoded = read_catalog_bytes(directory, generation, digest)?;
    let snapshot = decode_physical_catalog_snapshot(&encoded)?;
    if snapshot.generation != generation {
        return Err(CatalogError::Corrupt("catalog snapshot generation"));
    }
    Ok(Some(snapshot))
}

/// A published segment's path relative to the store root.
fn segment_source_path(generation: u64, sequence: u64, segment: &[u8; 32]) -> String {
    let name = sealed_segment_name(generation, sequence, segment);
    format!("{SEGMENTS_DIRECTORY}/{name}")
}

pub(super) fn sealed_segment_name(generation: u64, sequence: u64, segment: &[u8; 32]) -> String {
    format!("{generation}-{sequence}-{}{SEGMENT_SUFFIX}", hex(segment))
}

pub(super) fn catalog_snapshot_name(generation: u64, digest: &[u8; 32]) -> String {
    format!("{generation}-{}{CATALOG_SUFFIX}", hex(digest))
}

fn authority_sources(snapshot: &PhysicalCatalogSnapshot) -> Vec<SealedSource> {
    snapshot
        .segments
        .iter()
        .map(|item| SealedSource {
            path: segment_source_path(item.generation, item.sequence, &item.segment),
            generation: item.generation,
            sequence: item.sequence,
            segment: item.segment,
            stored_length: item.stored_length,
        })
        .collect()
}

/// The content authority before any repack has selected a content generation:
/// content still lives in segments and loose envelopes.
pub(super) fn no_content_generation() -> PhysicalContentGeneration {
    PhysicalContentGeneration {
        generation: 0,
        manifest: [0; 32],
    }
}

fn read_catalog_bytes(
    directory: &PrivateDirectory,
    generation: u64,
    digest: [u8; 32],
) -> Result<Vec<u8>, CatalogError> {
    let name = catalog_snapshot_name(generation, &digest);
    let file = directory.read_file(OsStr::new(&name)).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            CatalogError::Corrupt("catalog head references missing record")
        } else {
            CatalogError::Io(error)
        }
    })?;
    let mut encoded = Vec::new();
    file.take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut encoded)?;
    if encoded.len() as u64 > MAX_SNAPSHOT_BYTES {
        return Err(CatalogError::Corrupt("oversized catalog snapshot"));
    }
    if blake3::hash(&encoded).as_bytes() != &digest {
        return Err(CatalogError::Corrupt("catalog record identity"));
    }
    Ok(encoded)
}

/// Recovers the head when `catalog.head` is missing: the unique highest
/// generation whose authenticated snapshot names only segment files that are
/// present at their recorded lengths. Orphans (e.g. an interrupted repack's
/// snapshot whose segments were already removed) are skipped.
fn latest_catalog_head(
    directory: &PrivateDirectory,
    segments: &PrivateDirectory,
) -> Result<CatalogHead, CatalogError> {
    let mut latest = None;
    let mut ambiguous = false;
    let mut encoded = Vec::new();
    directory.names(|name, _, regular| {
        let Some((generation, digest)) = name
            .to_str()
            .filter(|_| regular)
            .and_then(|name| parse_canonical_publication_name(name, CATALOG_SUFFIX))
        else {
            return Ok(());
        };
        encoded.clear();
        directory
            .read_file(name)?
            .take(MAX_SNAPSHOT_BYTES + 1)
            .read_to_end(&mut encoded)?;
        if encoded.len() as u64 > MAX_SNAPSHOT_BYTES || blake3::hash(&encoded).as_bytes() != &digest
        {
            return Ok(());
        }
        let Ok(snapshot) = decode_physical_catalog_snapshot(&encoded) else {
            return Ok(());
        };
        if snapshot.generation != generation {
            return Ok(());
        }
        for source in &snapshot.segments {
            let name = sealed_segment_name(source.generation, source.sequence, &source.segment);
            if segments.regular_file_len(OsStr::new(&name))? != Some(source.stored_length) {
                return Ok(());
            }
        }
        match latest {
            Some((previous, _)) if previous > generation => {}
            Some((previous, _)) if previous == generation => ambiguous = true,
            _ => {
                latest = Some((generation, digest));
                ambiguous = false;
            }
        }
        Ok(())
    })?;
    if ambiguous {
        return Err(CatalogError::Corrupt(
            "multiple valid catalog heads at latest generation",
        ));
    }
    Ok(latest)
}

fn write_repack_intent(
    root: &PrivateDirectory,
    old: CatalogHead,
    new: (u64, [u8; 32]),
    durability: Durability,
) -> Result<(), CatalogError> {
    let encoded = encode_repack_intent(&RepackIntent {
        old: old.map(catalog_ref),
        new: catalog_ref(new),
    })?;
    atomic_write(root, OsStr::new(REPACK_INTENT_FILE), &encoded, durability)
}

fn flush_recovery_head(root: &PrivateDirectory, durability: Durability) -> io::Result<()> {
    if durability == Durability::Durable {
        crate::publication_fault::before("catalog.recovery-head-sync")?;
        root.sync()?;
        #[cfg(target_os = "macos")]
        crate::durability::full_sync(&root.read_file(OsStr::new(CATALOG_HEAD_FILE))?)?;
    }
    Ok(())
}

fn recover_repack_intent(
    root: &PrivateDirectory,
    segments: &PrivateDirectory,
    catalogs: &PrivateDirectory,
    current: CatalogHead,
    durability: Durability,
    before_retiring: &mut impl FnMut() -> io::Result<()>,
) -> Result<(), CatalogError> {
    let name = OsStr::new(REPACK_INTENT_FILE);
    let input = match root.read_file(name) {
        Ok(input) => input,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut encoded = Vec::new();
    // The intent contains two catalog references at most, not a snapshot.
    (&input).take(4097).read_to_end(&mut encoded)?;
    if encoded.len() > 4096 {
        return Err(CatalogError::Corrupt("oversized repack intent"));
    }
    let intent = decode_repack_intent(&encoded)?;
    let old = intent.old.map(catalog_head_pair);
    let new = catalog_head_pair(intent.new);
    if current != old && current != Some(new) {
        return Err(CatalogError::Corrupt("repack intent authority mismatch"));
    }
    before_retiring()?;
    if current == old {
        let snapshot_name = catalog_snapshot_name(new.0, &new.1);
        let snapshot_name = OsStr::new(&snapshot_name);
        // A prior rollback can have removed the snapshot, but only after its
        // replacement segment removals crossed the durability barrier.
        match catalogs.read_file(snapshot_name) {
            Ok(snapshot) => {
                rollback_repack_segments(segments, snapshot, new)?;
                if durability == Durability::Durable {
                    segments.sync()?;
                    // The snapshot is the record of which segment leaves to retire.
                    // On Darwin flush the device after syncing their directory.
                    #[cfg(target_os = "macos")]
                    crate::durability::full_sync(&input)?;
                }
                catalog_recovery_cut("segments-durable");
                catalogs.unlink(snapshot_name)?;
                catalog_recovery_cut("snapshot-unlinked");
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if durability == Durability::Durable {
            catalogs.sync()?;
            #[cfg(target_os = "macos")]
            crate::durability::full_sync(&input)?;
        }
    }
    // The authoritative head is self-describing. Do not retire the intent
    // until all rollback evidence is no longer needed.
    catalog_recovery_cut("before-intent-unlink");
    match root.unlink(name) {
        Ok(()) => {
            catalog_recovery_cut("intent-unlinked");
            if durability == Durability::Durable {
                root.sync()?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn rollback_repack_segments(
    segments: &PrivateDirectory,
    snapshot_file: File,
    new: (u64, [u8; 32]),
) -> Result<(), CatalogError> {
    let mut encoded = Vec::new();
    snapshot_file
        .take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut encoded)?;
    if encoded.len() as u64 > MAX_SNAPSHOT_BYTES {
        return Err(CatalogError::Corrupt("oversized repack snapshot"));
    }
    if blake3::hash(&encoded).as_bytes() != &new.1 {
        return Err(CatalogError::Corrupt("catalog record identity"));
    }
    let snapshot = decode_physical_catalog_snapshot(&encoded)?;
    if snapshot.generation != new.0 {
        return Err(CatalogError::Corrupt("repack intent new generation"));
    }
    for source in &snapshot.segments {
        let name = sealed_segment_name(source.generation, source.sequence, &source.segment);
        let name = OsStr::new(&name);
        if source.generation != new.0 {
            return Err(CatalogError::Corrupt(
                "repack intent replacement generation",
            ));
        }
        let file = match segments.read_file(name) {
            Ok(file) => file,
            // Already unlinked by an interrupted rollback. Other I/O
            // failures and misidentified files are not treated as absent.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let reader = SegmentReader::open(file)?;
        if reader.id().0 != source.segment || reader.metadata().total_length != source.stored_length
        {
            return Err(CatalogError::Corrupt("repack intent replacement segment"));
        }
        drop(reader);
        segments.unlink(name)?;
        catalog_recovery_cut("segment-unlinked");
    }
    Ok(())
}

#[inline]
fn catalog_recovery_cut(_step: &str) {
    #[cfg(test)]
    CATALOG_RECOVERY_TEST.with(|test| {
        if test.get() == Some(_step) {
            // Exit the child without unwinding or running Session::drop.
            std::process::exit(71);
        }
    });
}

#[cfg(test)]
thread_local! {
    pub(crate) static CATALOG_BEFORE_AUTHORITY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static CATALOG_RECOVERY_TEST: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

fn atomic_write(
    root: &PrivateDirectory,
    name: &OsStr,
    bytes: &[u8],
    durability: Durability,
) -> Result<(), CatalogError> {
    let file = with_catalog_temporary(root, bytes, durability, |temporary| {
        root.replace(temporary, name)?;
        if name == OsStr::new(CATALOG_HEAD_FILE) {
            catalog_recovery_cut("catalog-head-replaced");
        }
        Ok(())
    })?;
    if durability == Durability::Durable {
        if name == OsStr::new(CATALOG_HEAD_FILE) {
            crate::publication_fault::before("catalog.head-rename-sync")?;
        } else if name == OsStr::new(REPACK_INTENT_FILE) {
            crate::publication_fault::before("catalog.intent-rename-sync")?;
        }
        root.sync()?;
        // The file was synced before rename. On Darwin, the directory fsync
        // needs a subsequent device barrier before this record can authorize
        // irreversible retirement of the previous authority.
        #[cfg(target_os = "macos")]
        crate::durability::full_sync(&file)?;
    }
    drop(file);
    Ok(())
}

/// The consumer removes the owned temporary on success (by moving or unlinking it).
fn with_catalog_temporary(
    root: &PrivateDirectory,
    bytes: &[u8],
    durability: Durability,
    consume: impl FnOnce(&OsStr) -> Result<(), CatalogError>,
) -> Result<File, CatalogError> {
    let (name, mut file) = reserve_catalog_temporary(root)?;
    let temporary = temporary_leaf(&name);
    let result = (|| {
        file.write_all(bytes)?;
        durability.sync_file(&file)?;
        consume(temporary)?;
        Ok(file)
    })();
    if result.is_err() {
        let _ = root.unlink(temporary);
    }
    result
}

pub(super) fn temporary_leaf(name: &[u8; 10]) -> &OsStr {
    OsStr::new(std::str::from_utf8(name).expect("ASCII temporary name"))
}

pub(super) fn reserve_catalog_temporary(root: &PrivateDirectory) -> io::Result<([u8; 10], File)> {
    // Use the crash-recovery naming convention. A collision is not ours to delete.
    for _ in 0..16 {
        let mut random = uuid::Uuid::encode_buffer();
        let random = uuid::Uuid::new_v4().simple().encode_lower(&mut random);
        let mut name = *b".tmp000000";
        name[4..].copy_from_slice(&random.as_bytes()[..6]);
        match root.create_read_write(temporary_leaf(&name)) {
            Ok(file) => return Ok((name, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not reserve a catalog temporary",
    ))
}

fn remove_durable_file(
    directory: &PrivateDirectory,
    name: &OsStr,
    durability: Durability,
) -> Result<(), CatalogError> {
    match directory.unlink(name) {
        Ok(()) if durability == Durability::Durable => directory.sync()?,
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Ancestor syncs and locator checks made on this thread, for tests.
    pub(crate) static TEST_ANCESTOR_SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_LOCATOR_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn sync_created_ancestors(
    root: &PrivateDirectory,
    durability: Durability,
) -> Result<(), CatalogError> {
    #[cfg(test)]
    TEST_ANCESTOR_SYNCS.set(TEST_ANCESTOR_SYNCS.get() + 1);
    if durability == Durability::Durable {
        root.sync_ancestors()?;
    }
    Ok(())
}

fn i64_value(value: u64) -> Result<i64, CatalogError> {
    i64::try_from(value).map_err(|_| CatalogError::Corrupt("integer overflow"))
}

fn u64_value(value: i64) -> Result<u64, CatalogError> {
    u64::try_from(value).map_err(|_| CatalogError::Corrupt("negative locator integer"))
}

fn digest32(value: Vec<u8>) -> Result<[u8; 32], CatalogError> {
    value
        .try_into()
        .map_err(|_| CatalogError::Corrupt("locator digest"))
}

fn try_lock_exclusive(file: &File) -> Result<(), CatalogError> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => Err(CatalogError::Busy),
        Err(std::fs::TryLockError::Error(error)) => Err(CatalogError::Io(error)),
    }
}

fn hex(bytes: &[u8; 32]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(64);
    for byte in bytes {
        result.push(DIGITS[(byte >> 4) as usize] as char);
        result.push(DIGITS[(byte & 15) as usize] as char);
    }
    result
}

#[cfg(test)]
mod delta_layout_tests {
    use super::*;
    use crate::packed::segment::CONTENT_NAMESPACE;

    fn entry(namespace: u8, digest: u8) -> RepackInventoryEntry {
        RepackInventoryEntry {
            source: RecordSource::Loose,
            namespace,
            kind: 0,
            digest: [digest; 32],
            logical_length: 1,
        }
    }

    /// Sorted inventory of metadata records with digests `[d; 32]`.
    fn metadata(digests: &[u8]) -> Vec<RepackInventoryEntry> {
        digests
            .iter()
            .map(|digest| entry(METADATA_NAMESPACE, *digest))
            .collect()
    }

    fn bases(pairs: &[(u8, u8)]) -> BTreeMap<[u8; 32], [u8; 32]> {
        pairs
            .iter()
            .map(|(target, base)| ([*target; 32], [*base; 32]))
            .collect()
    }

    fn layout(
        inventory: &[RepackInventoryEntry],
        pairs: &[(u8, u8)],
    ) -> (Vec<usize>, Vec<Option<usize>>) {
        delta_layout(inventory, &bases(pairs)).unwrap()
    }

    #[test]
    fn chains_are_written_base_first_and_contiguously() {
        // Digest 1 deltas against 3, which deltas against 4; 2 stands alone.
        let (order, planned) = layout(&metadata(&[1, 2, 3, 4]), &[(1, 3), (3, 4)]);
        assert_eq!(planned, [Some(2), None, Some(3), None]);
        assert_eq!(order, [1, 3, 2, 0]);
    }

    #[test]
    fn a_base_with_several_dependents_finishes_each_subtree_in_key_order() {
        // 5 is the base of 1 and 2; 3 depends on 1.
        let (order, _) = layout(&metadata(&[1, 2, 3, 5]), &[(1, 5), (2, 5), (3, 1)]);
        assert_eq!(order, [3, 0, 2, 1]);
    }

    #[test]
    fn missing_self_and_content_bases_are_dropped() {
        // Inventory sorts by (namespace, digest); content follows metadata.
        let mut inventory = metadata(&[1, 2]);
        inventory.push(entry(CONTENT_NAMESPACE, 7));
        // 1 names a base outside the inventory, 2 names itself, and the
        // content record is never a delta target.
        let (order, planned) = layout(&inventory, &[(1, 9), (2, 2), (7, 1)]);
        assert_eq!(planned, [None, None, None]);
        assert_eq!(order, [0, 1, 2]);
    }

    #[test]
    fn cycles_are_laid_out_completely_from_their_smallest_member() {
        let (order, planned) = layout(&metadata(&[1, 2, 3]), &[(1, 2), (2, 1), (3, 3)]);
        assert_eq!(planned, [Some(1), Some(0), None]);
        // 3 is a real root; the cycle starts at its smallest key and the
        // writer stores that first member whole (its base is not yet written).
        assert_eq!(order, [2, 0, 1]);
    }

    #[test]
    fn layout_is_deterministic_for_equal_inputs() {
        let inventory = metadata(&(1..=40).collect::<Vec<_>>());
        let pairs = (1..40)
            .map(|digest| (digest, digest + 1))
            .collect::<Vec<_>>();
        let first = layout(&inventory, &pairs);
        assert_eq!(first, layout(&inventory, &pairs));
        // A single 40-long chain is laid out tip first, oldest last.
        assert_eq!(first.0, (0..40).rev().collect::<Vec<_>>());
    }
}
