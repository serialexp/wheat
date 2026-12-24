use super::*;

fn locator_lost(root: &Path) {
    // Remove just the database; a clean closed fixture has no sidecars.
    for sidecar in &LOCATOR_FILES[1..] {
        assert!(!root.join(sidecar).exists(), "fixture has {sidecar}");
    }
    fs::remove_file(root.join(LOCATOR_FILE)).unwrap();
}

fn refused(root: &Path) {
    let result = PackedCatalog::open(root, Durability::Durable);
    assert!(matches!(
        result,
        Err(CatalogError::Corrupt(
            "established locator database missing"
        ))
    ));
    assert!(!root.join(LOCATOR_FILE).exists());
}

#[test]
fn established_empty_catalog_does_not_bootstrap_a_lost_locator() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().join("packed");
    PackedCatalog::create_test(root, Durability::Durable, DEFAULT_ACTIVE_TARGET_BYTES)
        .unwrap()
        .close()
        .unwrap();
    assert!(!root.join(SESSION_FILE).exists());
    let head = fs::read(root.join(CATALOG_HEAD_FILE)).unwrap();
    let active = fs::read(root.join(ACTIVE_FILE)).unwrap();
    locator_lost(root);
    refused(root);
    assert!(!root.join(SESSION_FILE).exists());
    assert_eq!(fs::read(root.join(CATALOG_HEAD_FILE)).unwrap(), head);
    assert_eq!(fs::read(root.join(ACTIVE_FILE)).unwrap(), active);
}

#[test]
fn lost_locator_does_not_erase_repack_intent_or_trim_torn_active() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().join("packed");
    let mut store =
        PackedCatalog::create_test(root, Durability::Durable, DEFAULT_ACTIVE_TARGET_BYTES).unwrap();
    store
        .put_records(&[CheckedRecord::content(wheat_core::VerifiedContent::new(
            b"keep the active prefix",
        ))])
        .unwrap();
    store.close().unwrap();
    // Rollback after unpublished replacement files are removed but before the
    // intent itself is retired is a supported recovery state.
    let held = PrivateDirectory::open(root, false).unwrap();
    write_repack_intent(&held, None, (0, [7; 32]), Durability::Durable).unwrap();
    let intent = fs::read(root.join(REPACK_INTENT_FILE)).unwrap();
    let mut active = fs::read(root.join(ACTIVE_FILE)).unwrap();
    active.extend([0xde, 0xad]);
    fs::write(root.join(ACTIVE_FILE), &active).unwrap();
    fs::write(root.join(SESSION_FILE), b"keep existing session evidence").unwrap();
    locator_lost(root);
    refused(root);
    assert_eq!(
        fs::read(root.join(REPACK_INTENT_FILE)).ok().as_deref(),
        Some(intent.as_slice())
    );
    assert_eq!(fs::read(root.join(ACTIVE_FILE)).unwrap(), active);
    assert_eq!(
        fs::read(root.join(SESSION_FILE)).unwrap(),
        b"keep existing session evidence"
    );
}

#[test]
fn bad_locator_leaves_missing_head_torn_tail_and_temp_as_observed() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().join("packed");
    let mut store =
        PackedCatalog::create_test(root, Durability::Durable, DEFAULT_ACTIVE_TARGET_BYTES).unwrap();
    store
        .put_records(&[CheckedRecord::content(wheat_core::VerifiedContent::new(
            b"keep the active prefix",
        ))])
        .unwrap();
    store.close().unwrap();
    let db = root.join(LOCATOR_FILE);
    fs::write(&db, b"not sqlite").unwrap();
    let missing_head = root.join(CATALOG_HEAD_FILE);
    fs::remove_file(&missing_head).unwrap();
    let mut active = fs::read(root.join(ACTIVE_FILE)).unwrap();
    active.extend([0xde, 0xad]);
    fs::write(root.join(ACTIVE_FILE), &active).unwrap();
    let temporary = root.join(SEGMENTS_DIRECTORY).join(".tmpP12345");
    fs::write(&temporary, b"interrupted staging evidence").unwrap();
    let result = PackedCatalog::open(root, Durability::Durable);
    assert!(matches!(result, Err(CatalogError::Database(_))));
    assert!(!missing_head.exists(), "the absent head was synthesized");
    assert!(!root.join(SESSION_FILE).exists());
    assert_eq!(fs::read(&db).unwrap(), b"not sqlite");
    assert_eq!(fs::read(root.join(ACTIVE_FILE)).unwrap(), active);
    assert_eq!(
        fs::read(temporary).unwrap(),
        b"interrupted staging evidence"
    );
}

#[test]
fn established_locator_does_not_read_or_delete_a_rollback_journal() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().join("packed");
    PackedCatalog::create_test(root, Durability::Durable, DEFAULT_ACTIVE_TARGET_BYTES)
        .unwrap()
        .close()
        .unwrap();
    let db = root.join(LOCATOR_FILE);
    let journal = root.join("catalog-locator.sqlite3-journal");
    assert!(!journal.exists());
    // Unexpected in the established checked WAL mode. Refuse before SQLite
    // can normalize it, including when the bytes do not form a hot journal.
    let evidence = b"unexplained rollback journal evidence";
    let before = fs::read(&db).unwrap();
    fs::write(&journal, evidence).unwrap();
    let result = PackedCatalog::open(root, Durability::Durable);
    assert!(matches!(
        result,
        Err(CatalogError::Corrupt(
            "unexpected established locator rollback journal"
        ))
    ));
    assert_eq!(fs::read(journal).unwrap(), evidence);
    assert_eq!(fs::read(db).unwrap(), before);
    assert!(!root.join(SESSION_FILE).exists());
}

// Keep the real locator schema and pending index, so their preparation alone
// cannot establish that the loose checkpoint and pending rows are safe to use.
mod malformed_pending {
    use super::*;
    use crate::{ObjectStoreError, PackedObjectStore, publication_fault::capture};
    use rusqlite::{OpenFlags, config::DbConfig, params_from_iter, types::Value};
    use std::path::PathBuf;

    const TEMPORARY: &str = "segments/.tmpP12345";
    const ADOPTION: &str = "packed.locator.adoption";

    enum Malformed {
        Kind(Value),
        Digest(Value),
        Length(Value),
    }

    impl Malformed {
        fn pending_row(self) -> [Value; 3] {
            let [mut kind, mut digest, mut length] = [
                Value::Integer(1),
                Value::Blob(vec![0x2a; 32]),
                Value::Integer(0),
            ];
            match self {
                Self::Kind(value) => kind = value,
                Self::Digest(value) => digest = value,
                Self::Length(value) => length = value,
            }
            [kind, digest, length]
        }
    }

    fn recovery_fixture() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let store_root = root.path().join("store");
        let store = PackedObjectStore::create(&store_root).unwrap();
        store
            .content_store()
            .put(b"keep the active prefix")
            .unwrap();
        store.close().unwrap();
        let packed = store_root.join("packed");

        assert!(!packed.join(SESSION_FILE).exists());
        for sidecar in &LOCATOR_FILES[1..] {
            assert!(!packed.join(sidecar).exists(), "fixture has {sidecar}");
        }
        fs::remove_file(packed.join(CATALOG_HEAD_FILE)).unwrap();
        let mut active = fs::read(packed.join(ACTIVE_FILE)).unwrap();
        active.extend([0xde, 0xad]);
        fs::write(packed.join(ACTIVE_FILE), active).unwrap();
        fs::write(packed.join(TEMPORARY), b"interrupted staging evidence").unwrap();
        (root, packed)
    }

    fn read_pending_row(db: &Connection) -> Option<[Value; 3]> {
        db.query_row(
            "SELECT kind,digest,length FROM loose_file WHERE pending=1",
            [],
            |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]),
        )
        .optional()
        .unwrap()
    }

    fn main_only(path: &Path) -> Connection {
        let uri = format!(
            "file:{}?immutable=1",
            path.to_str()
                .unwrap()
                .replace('%', "%25")
                .replace('?', "%3F")
                .replace('#', "%23")
        );
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .unwrap()
    }

    fn read_recorded(db: &Connection) -> Value {
        db.query_row(
            "SELECT loose_recorded FROM checkpoint WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn commit_locator(
        packed: &Path,
        wal_only: bool,
        ignore_constraints: bool,
        recorded: Option<Value>,
        pending: Option<[Value; 3]>,
    ) {
        let path = packed.join(LOCATOR_FILE);
        let mut db = Connection::open(&path).unwrap();
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        db.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
        if ignore_constraints {
            db.execute_batch("PRAGMA ignore_check_constraints=ON;")
                .unwrap();
        }
        assert_eq!(read_recorded(&db), Value::Integer(1));
        let tx = db.transaction().unwrap();
        if let Some(recorded) = &recorded {
            assert_eq!(
                tx.execute(
                    "UPDATE checkpoint SET loose_recorded=?1 WHERE singleton=1",
                    [recorded],
                )
                .unwrap(),
                1
            );
        }
        if let Some(row) = &pending {
            assert_eq!(
                tx.execute(
                    "INSERT INTO loose_file(kind,digest,length,pending) VALUES(?1,?2,?3,1)",
                    params_from_iter(row),
                )
                .unwrap(),
                1
            );
        }
        tx.commit().unwrap();
        let committed_recorded = recorded.unwrap_or(Value::Integer(1));
        assert_eq!(read_recorded(&db), committed_recorded);
        assert_eq!(read_pending_row(&db), pending);
        if !wal_only {
            let checkpoint: (i64, i64, i64) = db
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .unwrap();
            assert_eq!(checkpoint, (0, 0, 0));
            db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)
                .unwrap();
        }
        db.close().unwrap();

        let main = main_only(&path);
        let wal = packed.join(LOCATOR_WAL_FILE);
        if wal_only {
            assert_eq!(read_recorded(&main), Value::Integer(1));
            assert_eq!(
                read_pending_row(&main),
                None,
                "pending row already backfilled"
            );
            assert!(fs::metadata(wal).unwrap().len() > 32, "no WAL frames");
        } else {
            assert_eq!(read_recorded(&main), committed_recorded);
            assert_eq!(read_pending_row(&main), pending);
            assert!(!wal.exists(), "main-only fixture left a WAL sidecar");
        }
    }

    fn assert_refused_before_recovery(field: Malformed, wal_only: bool) {
        let (_root, packed) = recovery_fixture();
        commit_locator(&packed, wal_only, true, None, Some(field.pending_row()));
        assert_evidence_preserved(&packed, wal_only, "malformed pending row");
    }

    fn assert_evidence_preserved(packed: &Path, wal_only: bool, corruption: &str) {
        let evidence = [
            CATALOG_HEAD_FILE,
            ACTIVE_FILE,
            TEMPORARY,
            SESSION_FILE,
            LOCATOR_FILE,
        ];
        let snapshot = |name: &str| match fs::read(packed.join(name)) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => panic!("could not snapshot {name}: {error}"),
        };
        let before = evidence.map(&snapshot);
        // SQLite can create transient sidecars while reading a main-only WAL
        // database. Only a preexisting WAL holds evidence we must preserve.
        let wal_before = wal_only.then(|| fs::read(packed.join(LOCATOR_WAL_FILE)).unwrap());
        // Exercise the real durable store open, not the loose-row decoder in
        // isolation: it can report corruption after the catalog already recovered.
        let (result, sites) = capture(None, || {
            PackedObjectStore::open(packed.parent().unwrap()).map(drop)
        });
        let mut changed: Vec<_> = evidence
            .into_iter()
            .zip(before)
            .filter_map(|(name, before)| (snapshot(name) != before).then_some(name))
            .collect();
        if let Some(wal_before) = wal_before
            && snapshot(LOCATOR_WAL_FILE).as_ref() != Some(&wal_before)
        {
            changed.push(LOCATOR_WAL_FILE);
        }
        let adopted = sites.contains(&ADOPTION);
        assert!(
            matches!(
                result,
                Err(ObjectStoreError::Integrity(_) | ObjectStoreError::Backend(_))
            ) && changed.is_empty()
                && !adopted,
            "expected {corruption} to be refused before recovery; \
             open: {result:?}, changed evidence: {changed:?}, reached adoption: {adopted}"
        );
    }

    #[test]
    fn main_only_rejects_unknown_pending_kind_before_recovery() {
        assert_refused_before_recovery(Malformed::Kind(Value::Integer(2)), false);
    }

    #[test]
    fn main_only_rejects_text_pending_kind_before_recovery() {
        assert_refused_before_recovery(Malformed::Kind(Value::Text("content".into())), false);
    }

    #[test]
    fn main_only_rejects_short_pending_digest_before_recovery() {
        assert_refused_before_recovery(Malformed::Digest(Value::Blob(vec![0x2a; 31])), false);
    }

    #[test]
    fn main_only_rejects_same_width_text_pending_digest_before_recovery() {
        assert_refused_before_recovery(Malformed::Digest(Value::Text("a".repeat(32))), false);
    }

    #[test]
    fn main_only_rejects_negative_pending_length_before_recovery() {
        assert_refused_before_recovery(Malformed::Length(Value::Integer(-1)), false);
    }

    #[test]
    fn main_only_rejects_real_pending_length_before_recovery() {
        assert_refused_before_recovery(Malformed::Length(Value::Real(0.5)), false);
    }

    #[test]
    fn wal_only_rejects_malformed_pending_digest_before_adoption_or_recovery() {
        assert_refused_before_recovery(Malformed::Digest(Value::Blob(vec![0x2a; 31])), true);
    }

    fn assert_unrecorded_intent_refused(kind: LooseKind, length: i64, wal_only: bool) {
        let (_root, packed) = recovery_fixture();
        // A write before the file is installed has length zero. A removal
        // after unlink retains the old nonzero length. Both need recovery even
        // though the target file is absent and all settled byte totals are zero.
        commit_locator(
            &packed,
            wal_only,
            false,
            Some(Value::Integer(0)),
            Some([
                Value::Integer(kind.code()),
                Value::Blob(vec![0x2a; 32]),
                Value::Integer(length),
            ]),
        );
        assert_evidence_preserved(
            &packed,
            wal_only,
            "unrecorded loose files with pending intent",
        );
    }

    #[test]
    fn main_only_rejects_unrecorded_loose_files_with_pending_install() {
        assert_unrecorded_intent_refused(LooseKind::Object, 0, false);
    }

    #[test]
    fn main_only_rejects_unrecorded_loose_files_with_pending_removal() {
        assert_unrecorded_intent_refused(LooseKind::Content, 19, false);
    }

    #[test]
    fn wal_only_rejects_unrecorded_loose_files_with_pending_install() {
        assert_unrecorded_intent_refused(LooseKind::Content, 0, true);
    }

    #[test]
    fn wal_only_rejects_unrecorded_loose_files_with_pending_removal() {
        assert_unrecorded_intent_refused(LooseKind::Object, 19, true);
    }

    #[test]
    fn main_only_rejects_non_boolean_integer_loose_recorded_before_recovery() {
        let (_root, packed) = recovery_fixture();
        commit_locator(&packed, false, true, Some(Value::Integer(2)), None);
        assert_evidence_preserved(&packed, false, "non-boolean loose_recorded");
    }

    #[test]
    fn main_only_rejects_text_loose_recorded_before_recovery() {
        let (_root, packed) = recovery_fixture();
        commit_locator(
            &packed,
            false,
            true,
            Some(Value::Text("unset".into())),
            None,
        );
        assert_evidence_preserved(&packed, false, "text loose_recorded");
    }
}

mod pending_preflight {
    use super::*;
    use crate::{ObjectStoreError, PackedObjectStore, publication_fault::capture};
    use rusqlite::{StatementStatus, config::DbConfig};

    #[test]
    fn accepts_unrecorded_loose_files_without_pending_intent() {
        let temp = tempfile::tempdir().unwrap();
        let packed = temp.path().join("packed");
        let catalog =
            PackedCatalog::create_test(&packed, Durability::Durable, DEFAULT_ACTIVE_TARGET_BYTES)
                .unwrap();
        assert!(!catalog.loose_recorded().unwrap());
        assert!(catalog.pending_loose().unwrap().is_empty());
        catalog.close().unwrap();

        let catalog = PackedCatalog::open(&packed, Durability::Durable).unwrap();
        assert!(!catalog.loose_recorded().unwrap());
        assert!(catalog.pending_loose().unwrap().is_empty());
        catalog.close().unwrap();
    }

    #[test]
    fn completed_loose_removal_with_nonzero_length_is_settled_on_open() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("store");
        let store = PackedObjectStore::create_with_loose_threshold(&root, 0).unwrap();
        let content = store.content_store();
        let id = content.put(b"pending removal").unwrap();
        let path = content.path(id);
        let length = fs::metadata(&path).unwrap().len();
        assert!(length > 0);
        assert_eq!(store.stored_bytes().unwrap().loose_content, length);
        drop(content);
        store.close().unwrap();

        let locator = root.join("packed").join(LOCATOR_FILE);
        let mut db = Connection::open(&locator).unwrap();
        let tx = db.transaction().unwrap();
        // Mirror a removal intent: keep the prior physical length but take
        // the pending row out of the settled bytes.
        let pending_length: u64 = tx
            .query_row(
                "UPDATE loose_file SET pending=1 \
                 WHERE kind=1 AND digest=?1 AND pending=0 RETURNING length",
                [id.as_bytes().as_slice()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending_length, length);
        tx.execute(
            "UPDATE checkpoint SET loose_content_bytes=loose_content_bytes-?1 WHERE singleton=1",
            [pending_length],
        )
        .unwrap();
        tx.commit().unwrap();
        db.close().unwrap();
        fs::remove_file(&path).unwrap();

        let reopened = PackedObjectStore::open(&root).unwrap();
        assert_eq!(reopened.stored_bytes().unwrap().loose_content, 0);
        reopened.close().unwrap();
        let db = Connection::open(locator).unwrap();
        let rows: i64 = db
            .query_row("SELECT count(*) FROM loose_file", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0, "completed removal left a loose-file row");
        assert!(!path.exists());
    }

    #[test]
    fn missing_pending_index_in_wal_is_refused_before_adoption() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("store");
        PackedObjectStore::create(&root).unwrap().close().unwrap();
        let packed = root.join("packed");
        let locator = packed.join(LOCATOR_FILE);
        let main_before = fs::read(&locator).unwrap();
        let db = Connection::open(&locator).unwrap();
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        db.execute_batch("PRAGMA wal_autocheckpoint=0; DROP INDEX loose_file_pending;")
            .unwrap();
        db.close().unwrap();

        let wal = packed.join(LOCATOR_WAL_FILE);
        let wal_before = fs::read(&wal).unwrap();
        assert!(wal_before.len() > 32, "no WAL frames");
        assert_eq!(fs::read(&locator).unwrap(), main_before, "DDL backfilled");
        let (result, sites) = capture(None, || PackedObjectStore::open(&root).map(drop));
        assert!(
            matches!(&result, Err(ObjectStoreError::Backend(error)) if error.contains("loose_file_pending")),
            "expected missing pending-index error, got {result:?}"
        );
        assert!(!sites.contains(&"packed.locator.adoption"));
        assert!(!packed.join(SESSION_FILE).exists());
        assert_eq!(fs::read(wal).unwrap(), wal_before);
        assert_eq!(fs::read(locator).unwrap(), main_before);
    }

    #[test]
    fn pending_preflight_vm_work_is_independent_of_settled_rows() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let vm_steps = |pending: usize| {
            let mut query = db.prepare(locator::PENDING_LOOSE_PREFLIGHT).unwrap();
            let mut rows = query.query([]).unwrap();
            let mut count = 0;
            while rows.next().unwrap().is_some() {
                count += 1;
            }
            drop(rows);
            assert_eq!(count, pending);
            query.get_status(StatementStatus::VmStep)
        };
        let empty = vm_steps(0);
        db.execute_batch(
            "INSERT INTO loose_file VALUES (0,zeroblob(32),0,1), \
              (1,zeroblob(32),19,1), (1,CAST(printf('%032d',1) AS BLOB),37,1);",
        )
        .unwrap();
        let three = vm_steps(3);
        assert!(three > empty);

        db.execute_batch(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<32768) \
             INSERT INTO loose_file SELECT 0,CAST(printf('%032d',n) AS BLOB),1,0 FROM seq;",
        )
        .unwrap();
        assert_eq!(vm_steps(3), three);
        db.execute("DELETE FROM loose_file WHERE pending=1", [])
            .unwrap();
        assert_eq!(vm_steps(0), empty);
    }
}
