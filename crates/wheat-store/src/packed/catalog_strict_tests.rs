use super::*;
use crate::publication_fault::capture;

const DB_DEVICE_SYNC: &str = "sqlite.strict.database.device-sync";
const ADOPTION: &str = "packed.locator.adoption";

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, PackedCatalog) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("packed");
    let catalog =
        PackedCatalog::create_test(&root, Durability::Durable, DEFAULT_ACTIVE_TARGET_BYTES)
            .unwrap();
    (temp, root, catalog)
}

fn record(bytes: &[u8]) -> CheckedRecord<'_> {
    CheckedRecord::content(wheat_core::VerifiedContent::new(bytes))
}

fn cut(sites: &[&str], name: &str) -> usize {
    sites
        .iter()
        .position(|site| *site == name)
        .unwrap_or_else(|| panic!("did not reach {name}: {sites:?}"))
}

fn checkpoint_on_append(catalog: &PackedCatalog) {
    catalog
        .append_index
        .as_ref()
        .unwrap()
        .checked(|db| db.execute_batch("PRAGMA wal_autocheckpoint=1"))
        .unwrap();
}

#[test]
fn strict_locator_suppressed_append_checkpoint_poison_is_shared_and_preserves_evidence() {
    let value = record(b"locator auto-checkpoint");
    let (_temp, _root, mut good) = fixture();
    checkpoint_on_append(&good);
    let (result, sites) = capture(None, || good.put_records(&[value]));
    result.unwrap();
    let at = cut(&sites, DB_DEVICE_SYNC);

    let (_temp, root, mut catalog) = fixture();
    checkpoint_on_append(&catalog);
    let (result, failed) = capture(Some(at), || catalog.put_records(&[value]));
    assert_eq!(failed.get(at), Some(&DB_DEVICE_SYNC));
    assert!(matches!(result, Err(CatalogError::Database(_))));
    assert!(matches!(
        catalog.read_checkpoint(),
        Err(CatalogError::Database(_))
    ));
    assert!(catalog.put_records(&[]).is_err());
    drop(catalog);
    assert!(root.join(SESSION_FILE).is_file());
    assert!(
        std::fs::metadata(root.join(LOCATOR_WAL_FILE))
            .unwrap()
            .len()
            > 32
    );
    let mut reopened = PackedCatalog::open(&root, Durability::Durable).unwrap();
    assert!(
        reopened
            .get(value.namespace, value.digest)
            .unwrap()
            .is_some()
    );
    reopened.close().unwrap();
    assert!(!root.join(SESSION_FILE).exists());
}

#[test]
fn strict_locator_explicit_and_implicit_close_preserve_session_and_wal_after_suppressed_error() {
    let value = record(b"locator close checkpoint");
    let (_temp, _root, mut good) = fixture();
    good.put_records(&[value]).unwrap();
    let (result, sites) = capture(None, || good.close());
    result.unwrap();
    let at = cut(&sites, DB_DEVICE_SYNC);

    for explicit in [true, false] {
        let (_temp, root, mut catalog) = fixture();
        catalog.put_records(&[value]).unwrap();
        let wal = root.join(LOCATOR_WAL_FILE);
        let before = std::fs::read(&wal).unwrap();
        assert!(before.len() > 32);
        let (result, failed) = capture(Some(at), || {
            if explicit {
                Some(catalog.close())
            } else {
                drop(catalog);
                None
            }
        });
        assert_eq!(failed.get(at), Some(&DB_DEVICE_SYNC));
        if explicit {
            assert!(matches!(result, Some(Err(CatalogError::Database(_)))));
        }
        assert!(root.join(SESSION_FILE).is_file());
        assert_eq!(std::fs::read(&wal).unwrap(), before);
    }
}

#[test]
fn strict_locator_invalid_schema_preserves_main_wal_and_unclean_marker() {
    let (_temp, root, catalog) = fixture();
    catalog.close().unwrap();
    let db_path = root.join(LOCATOR_FILE);
    let db = Connection::open(&db_path).unwrap();
    db.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .unwrap();
    db.execute_batch("PRAGMA user_version = 99").unwrap();
    drop(db);
    let wal_path = root.join(LOCATOR_WAL_FILE);
    let before = (
        std::fs::read(&db_path).unwrap(),
        std::fs::read(&wal_path).unwrap(),
    );
    let session = root.join(SESSION_FILE);
    std::fs::write(&session, b"existing session evidence").unwrap();
    let result = PackedCatalog::open(&root, Durability::Durable);
    assert!(matches!(
        result,
        Err(CatalogError::Corrupt("locator schema version"))
    ));
    assert_eq!(
        std::fs::read(session).unwrap(),
        b"existing session evidence"
    );
    assert_eq!(
        (
            std::fs::read(db_path).unwrap(),
            std::fs::read(wal_path).unwrap()
        ),
        before
    );
}

#[test]
fn strict_locator_open_requires_adoption_even_when_wal_has_no_frames() {
    let (_temp, root, catalog) = fixture();
    catalog.close().unwrap();
    std::fs::write(root.join(SESSION_FILE), []).unwrap();
    let (result, sites) = capture(None, || PackedCatalog::open(&root, Durability::Durable));
    let at = cut(&sites, ADOPTION);
    result.unwrap().close().unwrap();
    std::fs::write(root.join(SESSION_FILE), []).unwrap();
    let (result, failed) = capture(Some(at), || PackedCatalog::open(&root, Durability::Durable));
    assert_eq!(failed.get(at), Some(&ADOPTION));
    assert!(result.is_err());
    assert!(root.join(SESSION_FILE).is_file());
}
#[test]
fn strict_locator_wal_high_water_catches_up_between_successive_short_readers() {
    let (_temp, root, mut catalog) = fixture();
    let seed = record(b"establish the active lookup");
    catalog.put_records(&[seed]).unwrap();
    checkpoint_on_append(&catalog);
    const HIGH_WATER: &str = "packed.locator.wal-high-water";
    let wal = root.join(LOCATOR_WAL_FILE);
    let limit = std::fs::metadata(&wal).unwrap().len() + 8 * 4096;
    catalog.index.test_wal_high_water(limit);
    let mut catchups = 0;
    let mut small_writes = 0;

    for n in 0_u64..16 {
        let bytes = n.to_le_bytes();
        let checked = record(&bytes);
        let mut put = catalog.begin_durable_put(&[checked]).unwrap();
        let job = catalog.next_append(&mut put).unwrap().unwrap();
        // Model the single primary SQLite read that may overlap AppendJob:
        // keep its actual SQLite cursor open during the append commit. No
        // statement/token escapes this scope, just as with the catalog mutex.
        let outcome = catalog
            .index
            .checked(|db| {
                let mut stmt = db.prepare("SELECT digest FROM locator")?;
                let mut rows = stmt.query([])?;
                assert!(rows.next()?.is_some());
                let (outcome, append_sites) = capture(None, || job.run());
                // Commit can write WAL frames but the checkpoint cannot drain past
                // this reader. A fresh reader next round exercises the same race.
                assert!(!append_sites.contains(&HIGH_WATER));
                Ok(outcome)
            })
            .unwrap();
        let before_gap = std::fs::metadata(&wal).unwrap().len();
        let (result, sites) = capture(None, || catalog.finish_put_append(&put, outcome));
        result.unwrap();
        let after_gap = std::fs::metadata(&wal).unwrap().len();
        if before_gap > limit {
            assert!(sites.contains(&HIGH_WATER));
            assert_eq!(
                after_gap, 0,
                "the actual WAL was not truncated at the reader gap"
            );
            catchups += 1;
        } else {
            assert!(!sites.contains(&HIGH_WATER));
            assert!(!sites.contains(&DB_DEVICE_SYNC));
            small_writes += 1;
        }
        assert!(after_gap <= limit);
    }
    assert!(
        catchups >= 2,
        "fixture did not repeatedly stall WAL restart: {catchups}"
    );
    assert!(
        small_writes > 0,
        "fixture did not exercise ordinary derived writes"
    );
}

fn hold_wal_reader(path: &Path, catalog: &mut PackedCatalog) -> Connection {
    // A distinct SQLite connection extends its snapshot beyond the catalog
    // mutex's cooperative reader gap. Surface BUSY without a real timeout.
    let reader = Connection::open_with_flags(
        path.join(LOCATOR_FILE),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    reader
        .set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(reader_locator_rows(&reader), 1);
    catalog
        .index
        .checked(|db| db.busy_timeout(std::time::Duration::ZERO))
        .unwrap();
    catalog.index.test_wal_high_water(0);
    reader
}

impl PackedCatalog {
    pub(in crate::packed) fn test_set_wal_high_water(&mut self, limit: u64) {
        self.index.test_wal_high_water(limit);
    }

    /// Pin a real external snapshot at the current WAL size, so the next
    /// transaction crosses the limit rather than inheriting existing pressure.
    pub(in crate::packed) fn test_pin_wal_at_high_water(
        &mut self,
        root: &Path,
    ) -> (Connection, std::path::PathBuf, u64) {
        let reader = hold_wal_reader(root, self);
        let wal = root.join(LOCATOR_WAL_FILE);
        let limit = std::fs::metadata(&wal).unwrap().len();
        assert!(limit > 0, "the fixture must pin a nonempty WAL");
        self.index.test_wal_high_water(limit);
        (reader, wal, limit)
    }
}

fn reader_locator_rows(reader: &Connection) -> u64 {
    reader
        .query_row("SELECT count(*) FROM locator", [], |row| row.get(0))
        .unwrap()
}

fn is_sqlite_busy(error: &CatalogError) -> bool {
    matches!(error, CatalogError::Database(rusqlite::Error::SqliteFailure(status, _))
        if status.extended_code.get() == rusqlite::ffi::SQLITE_BUSY)
}

#[test]
fn strict_locator_append_retries_high_water_busy_on_the_same_handle() {
    let (_temp, root, mut catalog) = fixture();
    let seed = record(b"establish the active lookup");
    let value = record(b"append while another connection holds a WAL snapshot");
    let later = record(b"a new append after high-water catch-up");
    catalog.put_records(&[seed]).unwrap();
    let before = catalog.active.state();

    let reader = hold_wal_reader(&root, &mut catalog);
    let wal = root.join(LOCATOR_WAL_FILE);

    let mut put = catalog.begin_durable_put(&[value]).unwrap();
    let outcome = catalog.next_append(&mut put).unwrap().unwrap().run();
    let (written, _) = outcome.written.appended().expect("synced active frame");
    assert!(matches!(outcome.indexed, Ok(2)), "locator commit failed");
    assert_eq!(catalog.active.state(), before);
    assert_eq!(catalog.locator_rows, 1);
    let (result, sites) = capture(None, || catalog.finish_put_append(&put, outcome));
    assert!(sites.contains(&"packed.locator.wal-high-water"));
    assert!(
        result.as_ref().is_err_and(is_sqlite_busy),
        "finish: {result:?}"
    );
    assert_eq!(reader_locator_rows(&reader), 1);
    let wal_len = std::fs::metadata(&wal).unwrap().len();
    assert!(wal_len > 0);
    let state_after_busy = catalog.active.state();
    let rows_after_busy = catalog.locator_rows;
    let blocked = catalog.put_records(&[later]);
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), wal_len);
    assert!(catalog.get(seed.namespace, seed.digest).unwrap().is_some());
    assert!(
        catalog
            .get(value.namespace, value.digest)
            .unwrap()
            .is_none()
    );
    reader.execute_batch("COMMIT").unwrap();
    drop(reader);

    // Retrying the failed put must drain the budget before even a deduplicated
    // write returns success, and must not rewrite the already committed frame.
    let (retry, sites) = capture(None, || catalog.put_records(&[value]));
    assert!(
        retry
            .expect("retry the committed put on the same handle")
            .is_empty()
    );
    assert!(
        blocked.as_ref().is_err_and(is_sqlite_busy),
        "held reader: {blocked:?}"
    );
    assert!(sites.contains(&"packed.locator.wal-high-water"));
    assert_eq!(std::fs::metadata(wal).unwrap().len(), 0);
    assert_eq!(state_after_busy, before);
    assert_eq!(rows_after_busy, 1);
    assert_eq!(catalog.active.state(), written);
    assert_eq!(catalog.read_checkpoint().unwrap().unwrap().2, 2);
    assert_eq!(
        catalog
            .get(value.namespace, value.digest)
            .unwrap()
            .unwrap()
            .bytes(),
        value.bytes
    );
    assert!(
        catalog
            .get(later.namespace, later.digest)
            .unwrap()
            .is_none()
    );
    assert_eq!(catalog.put_records(&[later]).unwrap().len(), 1);
    assert_eq!(catalog.locator_rows, 3);
    catalog.close().unwrap();
}

#[test]
fn strict_locator_seal_finishes_both_post_head_writes_under_wal_pressure() {
    let (_temp, root, mut catalog) = fixture();
    let seed = record(b"active content to seal under reader pressure");
    let later = record(b"unrelated append must wait for WAL restart");
    catalog.put_records(&[seed]).unwrap();
    let before = catalog.active.state();
    let (reader, wal, limit) = catalog.test_pin_wal_at_high_water(&root);
    let checkpoint_generation = || -> Option<u64> {
        reader
            .query_row(
                "SELECT catalog_generation FROM checkpoint WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(checkpoint_generation(), None);

    let result = catalog.seal_active();
    assert!(
        result.is_ok(),
        "the admitted seal must return its committed outcome: {result:?}"
    );
    let head = read_catalog_head(&catalog.session.root).unwrap();
    assert!(head.is_some(), "the seal did not publish its head");
    assert!(
        !catalog.poisoned,
        "a blocked checkpoint poisoned the sealed writer: {result:?}"
    );
    assert_eq!(catalog.generation.zip(catalog.head), head);
    assert_eq!(catalog.sealed_sources.len(), 1);
    let source = &catalog.sealed_sources[0].path;
    // Both SQL writes after the head must commit: source rewrite first,
    // then the replacement empty active's checkpoint. Inspect before any
    // normal get can repair the derived state and conceal a partial seal.
    assert_eq!(
        catalog
            .lookup_locator(seed.namespace, seed.digest)
            .unwrap()
            .unwrap()
            .5,
        *source
    );
    let active = catalog.active.state();
    assert_ne!(active, before);
    assert_eq!(active.object_count, 0);
    assert_eq!(catalog.read_checkpoint().unwrap(), Some((head, active, 1)));
    assert_eq!(catalog.locator_rows, 1);
    assert_eq!(checkpoint_generation(), None);
    let wal_len = std::fs::metadata(&wal).unwrap().len();
    assert!(
        wal_len > limit,
        "the admitted seal did not cross high water"
    );

    let blocked = catalog.put_records(&[later]);
    assert!(
        blocked.as_ref().is_err_and(is_sqlite_busy),
        "held reader: {blocked:?}"
    );
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), wal_len);
    assert_eq!(catalog.active.state(), active);
    assert_eq!(catalog.read_checkpoint().unwrap(), Some((head, active, 1)));
    assert!(
        catalog
            .lookup_locator(later.namespace, later.digest)
            .unwrap()
            .is_none()
    );

    reader.execute_batch("COMMIT").unwrap();
    drop(reader);
    assert!(catalog.put_records(&[seed]).unwrap().is_empty());
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    assert_eq!(catalog.active.state(), active);
    assert_eq!(read_catalog_head(&catalog.session.root).unwrap(), head);
    assert_eq!(
        catalog
            .get(seed.namespace, seed.digest)
            .unwrap()
            .unwrap()
            .bytes(),
        seed.bytes
    );
    assert_eq!(catalog.put_records(&[later]).unwrap().len(), 1);
    assert_eq!(catalog.locator_rows, 2);
    assert_eq!(read_catalog_head(&catalog.session.root).unwrap(), head);
    catalog.close().unwrap();
}

#[test]
fn strict_locator_hinted_append_does_not_acknowledge_while_wal_is_blocked() {
    use crate::{ContentItem, PackedObjectStore, RepositoryStore};
    use futures::executor::block_on;
    use wheat_core::VerifiedContent;

    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    let store = PackedObjectStore::create(&storage).unwrap();
    let content = store.content_store();
    let seed = content.put(b"existing packed content").unwrap();
    let value = VerifiedContent::new(b"whole-write fallback for a missing delta base".as_slice());
    let missing_base = VerifiedContent::new(b"an absent base".as_slice()).id();
    let items = [ContentItem::new(value, Some(missing_base))];
    let packed = storage.join("packed");
    let reader = hold_wal_reader(&packed, &mut store.test_catalog().unwrap());
    let wal = packed.join(LOCATOR_WAL_FILE);
    let put_publication = || block_on(store.put_publication(&[], &items));
    let (result, sites) = capture(None, put_publication);
    assert!(
        result.is_err(),
        "append was acknowledged under reader pressure"
    );
    assert!(sites.contains(&"packed.locator.wal-high-water"));
    let wal_len = std::fs::metadata(&wal).unwrap().len();
    assert!(wal_len > 0);

    let (retry, sites) = capture(None, put_publication);
    assert!(
        retry.is_err(),
        "hinted publication acknowledged undrained WAL"
    );
    assert!(sites.contains(&"packed.locator.wal-high-water"));
    assert!(content.put_with_base(value, missing_base).is_err());
    assert!(content.put_many_with_bases(&items, 1).is_err());
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), wal_len);
    assert!(content.observed_contains(seed));
    assert!(!content.observed_contains(value.id()));

    reader.execute_batch("COMMIT").unwrap();
    drop(reader);
    let (retry, sites) = capture(None, put_publication);
    assert!(retry.unwrap().content.is_empty());
    assert!(sites.contains(&"packed.locator.wal-high-water"));
    assert_eq!(std::fs::metadata(wal).unwrap().len(), 0);
    assert_eq!(content.get(value.id()).unwrap(), value.bytes());
    assert_eq!(store.test_catalog().unwrap().locator_rows, 2);
    drop(content);
    store.close().unwrap();
}

#[test]
fn strict_locator_close_after_high_water_busy_drains_or_preserves_evidence() {
    let seed = record(b"establish a reader snapshot before close");
    let value = record(b"synced frame awaiting WAL restart at close");
    for explicit in [false, true] {
        for reader_remains in [false, true] {
            let (_temp, root, mut catalog) = fixture();
            catalog.put_records(&[seed]).unwrap();
            let reader = hold_wal_reader(&root, &mut catalog);
            assert!(
                catalog
                    .put_records(&[value])
                    .as_ref()
                    .is_err_and(is_sqlite_busy)
            );
            let wal = root.join(LOCATOR_WAL_FILE);
            let wal_before = std::fs::read(&wal).unwrap();
            assert!(!wal_before.is_empty());
            if !reader_remains {
                reader.execute_batch("COMMIT").unwrap();
            }
            if explicit {
                let result = catalog.close();
                if reader_remains {
                    assert!(
                        result.as_ref().is_err_and(is_sqlite_busy),
                        "close: {result:?}"
                    );
                } else {
                    result.unwrap();
                }
            } else {
                drop(catalog);
            }
            drop(reader);
            let session = root.join(SESSION_FILE);
            if !explicit || reader_remains {
                assert!(session.is_file());
                assert_eq!(std::fs::read(&wal).unwrap(), wal_before);
            } else {
                assert!(!session.exists());
            }
            let mut reopened = PackedCatalog::open(&root, Durability::Durable).unwrap();
            assert!(
                reopened
                    .get(value.namespace, value.digest)
                    .unwrap()
                    .is_some()
            );
            assert_eq!(reopened.locator_rows, 2);
            reopened.close().unwrap();
        }
    }
}

#[test]
fn strict_locator_rechecks_wal_without_a_session_and_preserves_it_on_failed_adoption() {
    let value = record(b"locator recovery checkpoint");
    let preserve_wal = |catalog: &mut PackedCatalog| {
        catalog.put_records(&[value]).unwrap();
        catalog.session.set_clean(false);
    };
    let (_temp, root, mut good) = fixture();
    preserve_wal(&mut good);
    drop(good);
    std::fs::remove_file(root.join(SESSION_FILE)).unwrap();
    let (result, sites) = capture(None, || PackedCatalog::open(&root, Durability::Durable));
    let at = cut(&sites, DB_DEVICE_SYNC);
    let adoption = cut(&sites, ADOPTION);
    assert!(
        at < adoption,
        "the checked DB sync must precede the adoption fence"
    );
    result.unwrap().close().unwrap();

    let (_temp, root, mut catalog) = fixture();
    preserve_wal(&mut catalog);
    drop(catalog);
    let marker = root.join(SESSION_FILE);
    std::fs::remove_file(&marker).unwrap();
    let wal = root.join(LOCATOR_WAL_FILE);
    let before = std::fs::read(&wal).unwrap();
    let (result, failed) = capture(Some(at), || PackedCatalog::open(&root, Durability::Durable));
    assert_eq!(failed.get(at), Some(&DB_DEVICE_SYNC));
    assert!(!failed.contains(&ADOPTION));
    assert!(matches!(result, Err(CatalogError::Database(_))));
    // Physical recovery has not started. The WAL alone remains evidence.
    assert!(!marker.exists());
    assert_eq!(std::fs::read(wal).unwrap(), before);
    let mut recovered = PackedCatalog::open(&root, Durability::Durable).unwrap();
    assert!(
        recovered
            .get(value.namespace, value.digest)
            .unwrap()
            .is_some()
    );
    recovered.close().unwrap();
    assert!(!marker.exists());
}

#[test]
fn strict_locator_normal_appends_and_full_loose_intents_use_distinct_sync_policies() {
    let (_temp, _root, mut catalog) = fixture();
    let sync_level = |index: &LocatorConnection| {
        let state: (String, i32) = index
            .checked(|db| {
                Ok((
                    db.pragma_query_value(None, "journal_mode", |row| row.get(0))?,
                    db.pragma_query_value(None, "synchronous", |row| row.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(state, ("wal".to_owned(), 1));
    };
    sync_level(&catalog.index);
    sync_level(catalog.append_index.as_ref().unwrap());
    const WAL_DEVICE_SYNC: &str = "sqlite.strict.wal.device-sync";
    let (result, derived) = capture(None, || {
        catalog.put_records(&[record(b"ordinary locator row")])
    });
    result.unwrap();
    assert!(
        !derived.contains(&WAL_DEVICE_SYNC),
        "ordinary derived commit synced WAL: {derived:?}"
    );
    let ids: Vec<[u8; 32]> = (0..512_u16)
        .map(|n| {
            let mut id = [0; 32];
            id[..2].copy_from_slice(&n.to_le_bytes());
            id
        })
        .collect();
    let mut owner = catalog.admit_loose_batch().unwrap();
    let (result, full) = capture(None, || {
        catalog.intend_loose_writes(LooseKind::Object, &ids, &mut owner)
    });
    assert_eq!(result.unwrap(), ids);
    assert_eq!(
        full.iter().filter(|site| **site == WAL_DEVICE_SYNC).count(),
        1,
        "one existing-WAL sync for the whole batch: {full:?}"
    );
    assert!(!full.contains(&DB_DEVICE_SYNC));
    sync_level(&catalog.index);
    sync_level(catalog.append_index.as_ref().unwrap());
    let mut retry_admission = catalog.admit_loose_batch().unwrap();
    let (result, retry) = capture(None, || {
        catalog.intend_loose_writes(LooseKind::Object, &ids, &mut retry_admission)
    });
    assert!(result.unwrap().is_empty());
    assert!(
        !retry.contains(&WAL_DEVICE_SYNC),
        "adopted no-op intent resynced WAL: {retry:?}"
    );
}
