//! Strict primary transactions must return checked commits even when a real
//! reader blocks the subsequent checkpoint. This is not append parking.

use super::*;
use crate::{packed::loose_files::LooseDirectories, publication_fault::capture};
use std::path::PathBuf;

const SEED: &[u8] = b"packed seed for a strict locator reader";
const UNRELATED: [u8; 32] = [0xff; 32];
const HIGH_WATER: &str = "packed.locator.wal-high-water";

fn record(bytes: &[u8]) -> CheckedRecord<'_> {
    CheckedRecord::content(wheat_core::VerifiedContent::new(bytes))
}

struct Fixture {
    // Drop the writer before removing the temporary directory.
    catalog: PackedCatalog,
    root: PathBuf,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("packed");
        let mut catalog =
            PackedCatalog::create_test(&root, Durability::Durable, DEFAULT_ACTIVE_TARGET_BYTES)
                .unwrap();
        assert!(catalog.index.is_strict());
        assert_eq!(catalog.put_records(&[record(SEED)]).unwrap().len(), 1);
        Self {
            catalog,
            root,
            _temp: temp,
        }
    }

    fn pin(&mut self) -> PinnedWal {
        let (reader, wal, limit) = self.catalog.test_pin_wal_at_high_water(&self.root);
        PinnedWal { reader, wal, limit }
    }

    fn loose(&self) -> LooseDirectories {
        LooseDirectories::of(&self.root).unwrap()
    }
}

struct PinnedWal {
    reader: Connection,
    wal: PathBuf,
    limit: u64,
}

impl PinnedWal {
    fn committed<T>(&self, operation: impl FnOnce() -> Result<T, CatalogError>) -> T {
        let (result, sites) = capture(None, operation);
        assert!(
            sites.contains(&HIGH_WATER),
            "no high-water checkpoint: {sites:?}"
        );
        assert!(fs::metadata(&self.wal).unwrap().len() > self.limit);
        result.expect("checkpoint-only BUSY must not replace a checked commit")
    }

    fn loose_row(&self, kind: LooseKind, id: [u8; 32]) -> Option<(u64, bool)> {
        self.reader
            .query_row(
                "SELECT length,pending FROM loose_file WHERE kind=?1 AND digest=?2",
                params![kind.code(), id.as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .unwrap()
    }

    fn assert_new_work_blocked(&self, catalog: &mut PackedCatalog) {
        let bytes = fs::read(&self.wal).unwrap();
        let active = catalog.active.state();
        let checkpoint = catalog.read_checkpoint().unwrap();
        let pending = catalog.pending_loose().unwrap();
        assert_busy(catalog.admit_loose_batch());
        assert_busy(catalog.put_records(&[record(b"unrelated packed append")]));
        assert_eq!(catalog.active.state(), active);
        assert_eq!(catalog.read_checkpoint().unwrap(), checkpoint);
        assert_eq!(catalog.pending_loose().unwrap(), pending);
        assert!(
            catalog.append_pending.is_none(),
            "unrelated append was parked"
        );
        assert!(!catalog.poisoned);
        assert_eq!(fs::read(&self.wal).unwrap(), bytes, "unrelated WAL writes");
    }

    fn release(self) -> PathBuf {
        self.reader.execute_batch("COMMIT").unwrap();
        drop(self.reader);
        self.wal
    }

    fn release_and_retry(self, catalog: &mut PackedCatalog) {
        let wal = self.release();
        // Prove admission drained the old WAL before a new transaction
        // could overwrite its frames.
        let mut admission = catalog.admit_loose_batch().unwrap();
        assert_eq!(fs::metadata(wal).unwrap().len(), 0);
        let owned = catalog
            .intend_loose_writes(LooseKind::Object, &[UNRELATED], &mut admission)
            .unwrap();
        assert_eq!(owned, [UNRELATED]);
        catalog
            .settle_loose(LooseKind::Object, &[(owned[0], None)])
            .unwrap();
        admission.finish();
    }
}

fn assert_busy<T>(result: Result<T, CatalogError>) {
    let error = result.err().expect("a new logical operation must wait");
    assert!(
        matches!(&error, CatalogError::Database(rusqlite::Error::SqliteFailure(status, _))
            if status.extended_code.get() == rusqlite::ffi::SQLITE_BUSY),
        "expected checkpoint BUSY, got {error:?}"
    );
}

fn write_loose(loose: &LooseDirectories, kind: LooseKind, id: [u8; 32], bytes: &[u8]) -> u64 {
    let path = loose.path(kind, &id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    fs::metadata(path).unwrap().len()
}

#[test]
fn strict_primary_loose_removal_returns_commit_and_gates_new_work() {
    let mut fixture = Fixture::new();
    let loose = fixture.loose();
    let kind = LooseKind::Object;
    let id = [1; 32];
    let length = write_loose(&loose, kind, id, b"object selected for removal");
    fixture.catalog.record_loose(&[(kind, id, length)]).unwrap();
    let pin = fixture.pin();
    let catalog = &mut fixture.catalog;

    catalog.prepare_write().unwrap();
    let mut retirement = catalog.track_loose_retirement().unwrap();
    let owned =
        pin.committed(|| catalog.intend_loose_removals(kind, &[id, UNRELATED], &mut retirement));
    assert_eq!(owned, [id]);
    assert_eq!(catalog.pending_loose().unwrap(), [(kind, id)]);
    assert!(catalog.loose_ids(kind).unwrap().is_empty());
    assert_eq!(catalog.loose_bytes().unwrap().objects, 0);
    assert_eq!(pin.loose_row(kind, id), Some((length, false)));
    pin.assert_new_work_blocked(catalog);

    // Unlike new work, the removal's own settlement can finish with the
    // debt still pinned. Reconcile the returned IDs against the namespace.
    fs::remove_file(loose.path(kind, &id)).unwrap();
    loose
        .reconcile_kind(catalog, kind, &owned, Durability::Durable, false)
        .unwrap();
    retirement.finish();
    assert!(catalog.pending_loose().unwrap().is_empty());
    assert!(catalog.loose_ids(kind).unwrap().is_empty());
    assert_eq!(catalog.loose_bytes().unwrap().objects, 0);
    assert_eq!(pin.loose_row(kind, id), Some((length, false)));
    pin.assert_new_work_blocked(catalog);
    pin.release_and_retry(catalog);
    fixture.catalog.close().unwrap();
}

fn exercise_owned_settlement(value: Option<&[u8]>) {
    let mut fixture = Fixture::new();
    let loose = fixture.loose();
    let kind = LooseKind::Content;
    let id = [2; 32];
    let mut admission = fixture.catalog.admit_loose_batch().unwrap();
    let owned = fixture
        .catalog
        .intend_loose_writes(kind, &[id], &mut admission)
        .unwrap();
    assert_eq!(owned, [id]);
    let pin = fixture.pin();
    let catalog = &mut fixture.catalog;
    assert_eq!(catalog.pending_loose().unwrap(), [(kind, id)]);
    assert_eq!(pin.loose_row(kind, id), Some((0, true)));
    let length = value.map(|bytes| write_loose(&loose, kind, id, bytes));
    assert_eq!(loose.lengths(kind, &owned).unwrap(), [(id, length)]);

    // In both cases the settlement itself is the first transaction to
    // cross high water; it must return success and consume only its intent.
    pin.committed(|| loose.reconcile_kind(catalog, kind, &owned, Durability::Durable, false));
    admission.finish();
    drop(admission);
    assert!(catalog.pending_loose().unwrap().is_empty());
    match length {
        Some(_) => assert_eq!(catalog.loose_ids(kind).unwrap(), [id]),
        None => assert!(catalog.loose_ids(kind).unwrap().is_empty()),
    }
    assert_eq!(catalog.loose_bytes().unwrap().content, length.unwrap_or(0));
    assert_eq!(pin.loose_row(kind, id), Some((0, true)));
    pin.assert_new_work_blocked(catalog);
    pin.release_and_retry(catalog);
    fixture.catalog.close().unwrap();
}

#[test]
fn strict_primary_owned_settlement_some_returns_commit_and_gates_new_work() {
    exercise_owned_settlement(Some(b"owned loose content now on disk"));
}

#[test]
fn strict_primary_owned_settlement_none_returns_commit_and_gates_new_work() {
    exercise_owned_settlement(None);
}

#[test]
fn strict_primary_loose_inventory_replacement_returns_commit_and_gates_new_work() {
    let mut fixture = Fixture::new();
    let loose = fixture.loose();
    let old = [3; 32];
    let object = [4; 32];
    let content = [5; 32];
    let old_len = write_loose(&loose, LooseKind::Object, old, b"old object inventory");
    fixture
        .catalog
        .record_loose(&[(LooseKind::Object, old, old_len)])
        .unwrap();
    fs::remove_file(loose.path(LooseKind::Object, &old)).unwrap();
    let objects = write_loose(&loose, LooseKind::Object, object, b"replacement object");
    let contents = write_loose(
        &loose,
        LooseKind::Content,
        content,
        b"replacement content file",
    );
    let pin = fixture.pin();
    let catalog = &mut fixture.catalog;
    let inventory = [
        (LooseKind::Object, object, objects),
        (LooseKind::Content, content, contents),
    ];

    pin.committed(|| catalog.record_loose(&inventory));
    assert!(catalog.loose_recorded().unwrap());
    assert_eq!(catalog.loose_ids(LooseKind::Object).unwrap(), [object]);
    assert_eq!(catalog.loose_ids(LooseKind::Content).unwrap(), [content]);
    let bytes = catalog.loose_bytes().unwrap();
    assert_eq!((bytes.objects, bytes.content), (objects, contents));
    assert!(catalog.pending_loose().unwrap().is_empty());
    assert_eq!(
        pin.loose_row(LooseKind::Object, old),
        Some((old_len, false))
    );
    assert_eq!(pin.loose_row(LooseKind::Object, object), None);
    assert_eq!(pin.loose_row(LooseKind::Content, content), None);
    pin.assert_new_work_blocked(catalog);
    pin.release_and_retry(catalog);
    fixture.catalog.close().unwrap();
}

#[test]
fn strict_primary_locator_rebuild_finishes_owned_continuation_before_gating_new_work() {
    let mut fixture = Fixture::new();
    let sources = fixture.catalog.begin_collection().unwrap();
    let built = build_collection(
        sources,
        &mut |_| Ok(Keep::Drop),
        DEFAULT_ACTIVE_TARGET_BYTES,
    )
    .unwrap();
    let pin = fixture.pin();
    let catalog = &mut fixture.catalog;
    let before = read_catalog_head(&catalog.session.root).unwrap().unwrap();
    let seed = record(SEED).record();

    // The plan was built before pinning. Publishing is a new admission;
    // the locator rebuild + cleanup belong to that same admitted publish.
    let retired = pin.committed(|| catalog.publish_collection(built, no_content_generation()));
    let after = read_catalog_head(&catalog.session.root).unwrap().unwrap();
    assert_eq!(after.0, before.0 + 1);
    assert_eq!(
        catalog.read_checkpoint().unwrap(),
        Some((Some(after), catalog.active.state(), 0))
    );
    assert_eq!(catalog.locator_rows, 0);
    assert!(
        catalog
            .lookup_locator(seed.namespace, seed.digest)
            .unwrap()
            .is_none()
    );
    assert!(!fixture.root.join(REPACK_INTENT_FILE).exists());
    assert!(!catalog.poisoned);
    let reader_generation: u64 = pin
        .reader
        .query_row(
            "SELECT catalog_generation FROM checkpoint WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reader_generation, before.0);
    pin.assert_new_work_blocked(catalog);
    pin.release_and_retry(catalog);
    drop(retired);
    fixture.catalog.close().unwrap();
}

#[test]
fn strict_primary_keyed_repair_returns_value_and_gates_new_work() {
    let mut fixture = Fixture::new();
    let seed = record(SEED).record();
    let correct = fixture
        .catalog
        .lookup_locator(seed.namespace, seed.digest)
        .unwrap()
        .unwrap();
    // Damage the derived locator only, not the authenticated segment or its checkpoint.
    fixture
        .catalog
        .index
        .checked(|db| db.execute("UPDATE locator SET offset=offset+1", []))
        .unwrap();
    let pin = fixture.pin();
    let catalog = &mut fixture.catalog;
    let found = pin
        .committed(|| catalog.get(seed.namespace, seed.digest))
        .unwrap();
    assert_eq!(found.bytes(), SEED);
    assert_eq!(
        catalog.lookup_locator(seed.namespace, seed.digest).unwrap(),
        Some(correct)
    );
    pin.assert_new_work_blocked(catalog);
    assert_eq!(
        catalog
            .get(seed.namespace, seed.digest)
            .unwrap()
            .unwrap()
            .bytes(),
        SEED
    );
    pin.release_and_retry(catalog);
    fixture.catalog.close().unwrap();
}

#[test]
fn strict_primary_checkpoint_debt_close_drains_or_preserves_committed_state() {
    for (explicit, pinned_at_close) in [(true, false), (true, true), (false, true)] {
        let mut fixture = Fixture::new();
        let kind = LooseKind::Object;
        let id = [6; 32];
        let length = write_loose(&fixture.loose(), kind, id, b"committed before close");
        let pin = fixture.pin();
        pin.committed(|| fixture.catalog.record_loose(&[(kind, id, length)]));
        assert!(fixture.catalog.append_pending.is_none());
        let wal = pin.wal.clone();
        let wal_before = fs::read(&wal).unwrap();
        let reader = if pinned_at_close {
            Some(pin)
        } else {
            pin.release();
            None
        };

        if explicit && pinned_at_close {
            assert_busy(fixture.catalog.close());
        } else if explicit {
            fixture.catalog.close().unwrap();
        } else {
            drop(fixture.catalog);
        }
        if let Some(reader) = reader {
            reader.release();
        }
        let session = fixture.root.join(SESSION_FILE);
        if pinned_at_close {
            assert!(session.is_file());
            assert_eq!(fs::read(&wal).unwrap(), wal_before);
        } else {
            assert!(!session.exists());
            assert!(!wal.exists() || fs::metadata(&wal).unwrap().len() == 0);
        }

        let reopened = PackedCatalog::open(&fixture.root, Durability::Durable).unwrap();
        assert!(reopened.pending_loose().unwrap().is_empty());
        assert_eq!(reopened.loose_ids(kind).unwrap(), [id]);
        assert_eq!(reopened.loose_bytes().unwrap().objects, length);
        reopened.close().unwrap();
    }
}
#[test]
fn strict_loose_admissions_bound_continuations_and_preserve_abandoned_owner() {
    let Fixture {
        mut catalog,
        root,
        _temp,
    } = Fixture::new();
    let mut admitted = (0..MAX_LOOSE_ADMISSIONS)
        .map(|_| catalog.admit_loose_batch().unwrap())
        .collect::<Vec<_>>();
    assert!(
        matches!(catalog.admit_loose_batch(), Err(CatalogError::Io(error))
        if error.kind() == io::ErrorKind::WouldBlock)
    );
    drop(admitted.pop());
    catalog.record_loose(&[]).unwrap();
    let mut interrupted = catalog.admit_loose_batch().unwrap();
    let kind = LooseKind::Object;
    let id = [42; 32];
    assert_eq!(
        catalog
            .intend_loose_writes(kind, &[id], &mut interrupted)
            .unwrap(),
        [id]
    );
    drop(interrupted);
    assert!(matches!(
        catalog.admit_loose_batch(),
        Err(CatalogError::Poisoned)
    ));
    assert_eq!(catalog.pending_loose().unwrap(), [(kind, id)]);
    drop(admitted);
    assert!(matches!(catalog.close(), Err(CatalogError::Poisoned)));
    assert!(root.join(SESSION_FILE).exists());
    let reopened = PackedCatalog::open(&root, Durability::Durable).unwrap();
    assert_eq!(reopened.pending_loose().unwrap(), [(kind, id)]);
    reopened.close().unwrap();
}
