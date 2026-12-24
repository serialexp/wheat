#![cfg(test)]

use std::os::unix::ffi::OsStrExt;

use rusqlite::ffi;

use super::{StrictConnection, StrictDatabase};

use crate::{PrivateDirectory, publication_fault::capture};

const WAL_BASE_SYNC: &str = "sqlite.strict.wal.base-sync";
const DB_DEVICE_SYNC: &str = "sqlite.strict.database.device-sync";

fn open_fixture(
    parent: &std::path::Path,
    held_parent: PrivateDirectory,
    witness: std::fs::File,
) -> StrictConnection {
    StrictDatabase::new(&held_parent, parent, "authority.db".as_ref(), &witness)
        .unwrap()
        .open()
        .unwrap()
}

fn fixture() -> (tempfile::TempDir, StrictConnection) {
    let temp = tempfile::tempdir().unwrap();
    let held = PrivateDirectory::open(temp.path(), false).unwrap();
    let witness = held.lock_file("authority.lock".as_ref()).unwrap();
    witness.lock().unwrap();
    let db = open_fixture(temp.path(), held, witness);
    db.checked(|db| {
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
         PRAGMA fullfsync=OFF;
         PRAGMA checkpoint_fullfsync=OFF;
         PRAGMA synchronous=FULL;
         CREATE TABLE IF NOT EXISTS authority (n INTEGER);",
        )
    })
    .unwrap();
    db.enable_checkpoint_on_close().unwrap();
    (temp, db)
}

#[test]
fn strict_sqlite_existing_open_does_not_create_a_main_file() {
    let temp = tempfile::tempdir().unwrap();
    let held = PrivateDirectory::open(temp.path(), false).unwrap();
    let witness = held.lock_file("authority.lock".as_ref()).unwrap();
    witness.lock().unwrap();
    let database =
        StrictDatabase::new(&held, temp.path(), "authority.db".as_ref(), &witness).unwrap();
    assert!(matches!(
        database.open_existing(),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.extended_code.get() == ffi::SQLITE_CANTOPEN
    ));
    assert_eq!(database.0.status(), ffi::SQLITE_OK);
    assert!(!temp.path().join("authority.db").exists());
    database.open().unwrap().close().unwrap();
    database.open_existing().unwrap().close().unwrap();
}

#[test]
fn strict_sqlite_full_commit_fails_at_native_wal_sync() {
    let (_temp, db) = fixture();
    let (result, sites) = capture(None, || {
        db.checked(|db| db.execute("INSERT INTO authority VALUES (41)", []))
    });
    result.unwrap();
    let wal_sync = sites
        .iter()
        .position(|&s| s == WAL_BASE_SYNC)
        .expect("WAL xSync was not checked");
    let (result, sites) = capture(Some(wal_sync), || {
        db.checked(|db| db.execute("INSERT INTO authority VALUES (42)", []))
    });
    assert_eq!(sites.get(wal_sync), Some(&WAL_BASE_SYNC));
    let rusqlite::Error::SqliteFailure(error, _) = result.unwrap_err() else {
        panic!("expected SQLite extended I/O failure")
    };
    assert_eq!(error.extended_code.get(), ffi::SQLITE_IOERR_FSYNC);
}

#[test]
fn strict_sqlite_checkpoint_checks_database_sync_before_reusing_wal() {
    let (_temp, db) = fixture();
    db.checked(|db| db.execute("INSERT INTO authority VALUES (41)", []))
        .unwrap();
    let (result, sites) = capture(None, || {
        db.checked(|db| db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)"))
    });
    result.unwrap();
    let database_flush = sites
        .iter()
        .position(|&s| s == DB_DEVICE_SYNC)
        .expect("checkpoint never checked the database device barrier");
    let (temp, db) = fixture();
    db.checked(|db| db.execute("INSERT INTO authority VALUES (41)", []))
        .unwrap();
    let wal = temp.path().join("authority.db-wal");
    let before = std::fs::metadata(&wal).unwrap().len();
    assert!(before > 32, "checkpoint fixture should have data frames");
    let (result, sites) = capture(Some(database_flush), || {
        db.checked(|db| db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)"))
    });
    assert_eq!(sites.get(database_flush), Some(&DB_DEVICE_SYNC));
    assert!(
        result.is_err(),
        "database sync error was not propagated: {sites:?}"
    );
    assert_eq!(std::fs::metadata(wal).unwrap().len(), before);
}

fn insert(db: &StrictConnection) -> rusqlite::Result<usize> {
    db.checked(|db| db.execute("INSERT INTO authority VALUES (42)", []))
}

fn occurrence(sites: &[&str], site: &str) -> usize {
    sites
        .iter()
        .position(|&candidate| candidate == site)
        .unwrap_or_else(|| panic!("missing {site}: {sites:?}"))
}

fn expect_code<T: std::fmt::Debug>(result: rusqlite::Result<T>, code: i32) {
    let rusqlite::Error::SqliteFailure(error, _) = result.unwrap_err() else {
        panic!("expected SQLite I/O status {code}")
    };
    assert_eq!(error.extended_code.get(), code);
}

#[test]
fn strict_sqlite_auto_checkpoint_latches_suppressed_error_across_peers() {
    let (_temp, db) = fixture();
    db.checked(|db| db.execute_batch("PRAGMA wal_autocheckpoint=1"))
        .unwrap();
    let (result, sites) = capture(None, || insert(&db));
    result.unwrap();
    let cut = occurrence(&sites, DB_DEVICE_SYNC);

    let (temp, mut db) = fixture();
    let mut peer = StrictDatabase(db.enrolled.clone()).open().unwrap();
    db.checked(|db| db.execute_batch("PRAGMA wal_autocheckpoint=1"))
        .unwrap();
    let mut raw_commit_returned_ok = false;
    let (result, sites) = capture(Some(cut), || {
        db.checked(|db| {
            let result = db.execute("INSERT INTO authority VALUES (42)", []);
            raw_commit_returned_ok = result.is_ok();
            result
        })
    });
    assert_eq!(sites.get(cut), Some(&DB_DEVICE_SYNC));
    assert!(
        raw_commit_returned_ok,
        "test must exercise SQLite's suppressed checkpoint error"
    );
    expect_code(result, ffi::SQLITE_IOERR_FSYNC);
    expect_code(
        peer.checked::<()>(|_| panic!("poisoned peer entered SQL")),
        ffi::SQLITE_IOERR_FSYNC,
    );
    expect_code(peer.close_inner(), ffi::SQLITE_IOERR_FSYNC);
    expect_code(db.close_inner(), ffi::SQLITE_IOERR_FSYNC);
    assert!(
        std::fs::metadata(temp.path().join("authority.db-wal"))
            .unwrap()
            .len()
            > 32
    );
}

#[test]
fn strict_sqlite_reports_suppressed_last_close_sync_error_and_preserves_wal() {
    let (_temp, mut db) = fixture();
    insert(&db).unwrap();
    let (result, sites) = capture(None, || db.close_inner());
    result.unwrap();
    let cut = occurrence(&sites, DB_DEVICE_SYNC);

    let (temp, mut db) = fixture();
    insert(&db).unwrap();
    let (result, sites) = capture(Some(cut), || db.close_inner());
    assert_eq!(sites.get(cut), Some(&DB_DEVICE_SYNC));
    expect_code(result, ffi::SQLITE_IOERR_FSYNC);
    assert!(!sites.contains(&"sqlite.strict.delete.unlink"));
    let wal = temp.path().join("authority.db-wal");
    assert!(std::fs::metadata(wal).unwrap().len() > 32);
    drop(db);

    let held = PrivateDirectory::open(temp.path(), false).unwrap();
    let witness = held.lock_file("authority.lock".as_ref()).unwrap();
    witness.lock().unwrap();
    let reopened = open_fixture(temp.path(), held, witness);
    let n: i64 = reopened
        .checked(|db| db.query_row("SELECT n FROM authority", [], |row| row.get(0)))
        .unwrap();
    assert_eq!(n, 42);
}

#[test]
fn strict_sqlite_failed_delete_barrier_is_not_noent_on_retry() {
    let (_temp, db) = fixture();
    let journal = db.enrolled.name(super::Kind::Journal);
    const DIR: &str = "sqlite.strict.delete.directory-sync";
    const DEVICE: &str = "sqlite.strict.delete.device-sync";
    // Re-drive the public VFS xDelete contract for an enrolled rollback name.
    let remove = |name: &std::ffi::CStr| {
        // SAFETY: enrolled registration has process lifetime; name is live.
        unsafe {
            let vfs = ffi::sqlite3_vfs_find(super::VFS_NAME.as_ptr());
            ((*vfs).xDelete.unwrap())(vfs, name.as_ptr(), 0)
        }
    };
    let journal_path = std::path::Path::new(std::ffi::OsStr::from_bytes(journal.to_bytes()));
    std::fs::write(journal_path, b"rollback fixture").unwrap();
    let (result, sites) = capture(Some(1), || remove(journal));
    assert_eq!(sites, ["sqlite.strict.delete.unlink", DIR]);
    assert_eq!(result, ffi::SQLITE_IOERR_DIR_FSYNC);
    assert!(!journal_path.exists());
    let (result, sites) = capture(None, || remove(journal));
    assert_eq!(result, ffi::SQLITE_IOERR_DIR_FSYNC);
    assert!(sites.is_empty());
    let journal = journal.to_owned();
    // Fresh cooperative enrollment checks retry's NOENT without bypassing its
    // directory/device barrier. The fixture WAL is still private and resumable.
    let temp = _temp;
    drop(db);
    let held = PrivateDirectory::open(temp.path(), false).unwrap();
    let witness = held.lock_file("authority.lock".as_ref()).unwrap();
    witness.lock().unwrap();
    let _fresh = open_fixture(temp.path(), held, witness);
    let (result, sites) = capture(None, || remove(&journal));
    assert_eq!(result, ffi::SQLITE_IOERR_DELETE_NOENT);
    assert_eq!(
        sites,
        [
            "sqlite.strict.delete.unlink",
            DIR,
            "durability.fsync",
            DEVICE,
            "durability.device-flush"
        ]
    );
}

const CHECKPOINT_EXIT_ROOT: &str = "WHEAT_STRICT_SQLITE_CHECKPOINT_EXIT_ROOT";
const CHECKPOINT_CHILD: &str =
    "strict_sqlite::tests::strict_sqlite_process_exit_before_database_device_sync_retains_wal";

thread_local! {
    static EXIT_BEFORE_DB_DEVICE_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static INJECT_CHECKPOINT_SIZE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CHECKPOINT_SIZE_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn checkpoint_size_fault() -> bool {
    CHECKPOINT_SIZE_FAULT.with(|armed| armed.replace(false))
}

pub(super) fn cut_before_device_sync(site: &str) {
    if site == "sqlite.strict.wal.device-sync" && INJECT_CHECKPOINT_SIZE.get() {
        CHECKPOINT_SIZE_FAULT.set(true);
    }
    if site == DB_DEVICE_SYNC && EXIT_BEFORE_DB_DEVICE_SYNC.get() {
        std::process::exit(86);
    }
}

#[test]
fn strict_sqlite_process_exit_before_database_device_sync_retains_wal() {
    let open = |parent: &std::path::Path| {
        let held = PrivateDirectory::open(parent, false).unwrap();
        let witness = held.lock_file("authority.lock".as_ref()).unwrap();
        witness.lock().unwrap();
        open_fixture(parent, held, witness)
    };
    if let Some(root) = std::env::var_os(CHECKPOINT_EXIT_ROOT) {
        let db = open(std::path::Path::new(&root));
        db.checked(|db| db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE authority(n INTEGER);" )).unwrap();
        insert(&db).unwrap();
        EXIT_BEFORE_DB_DEVICE_SYNC.set(true);
        db.checked(|db| db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)"))
            .unwrap();
        panic!("checkpoint device sync not reached");
    }

    let temp = tempfile::tempdir().unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CHECKPOINT_CHILD, "--nocapture"])
        .env(CHECKPOINT_EXIT_ROOT, temp.path())
        .output()
        .unwrap();
    assert_eq!(
        child.status.code(),
        Some(86),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    let wal = temp.path().join("authority.db-wal");
    assert!(std::fs::metadata(&wal).unwrap().len() > 32);
    let db = open(temp.path());
    let (checkpoint, sites) = capture(None, || {
        db.checked(|db| {
            db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((
                    row.get::<_, i32>(0)?,
                    row.get::<_, i32>(1)?,
                    row.get::<_, i32>(2)?,
                ))
            })
        })
    });
    assert_eq!(checkpoint.unwrap(), (0, 0, 0));
    assert!(
        sites.contains(&DB_DEVICE_SYNC),
        "adoption did not sync checkpointed data: {sites:?}"
    );
    assert_eq!(std::fs::metadata(wal).unwrap().len(), 0);
    assert_eq!(
        db.checked(|db| db.query_row("SELECT n FROM authority", [], |row| row.get::<_, i64>(0)))
            .unwrap(),
        42
    );
}

#[test]
fn strict_sqlite_commit_flush_cost_scales_with_transactions_not_rows() {
    let (_temp, db) = fixture();
    db.checked(|db| db.execute_batch("PRAGMA wal_autocheckpoint=0"))
        .unwrap();
    let (result, sites) = capture(None, || {
        db.checked(|db| {
            db.execute_batch(
                "BEGIN IMMEDIATE;
         WITH RECURSIVE items(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM items WHERE n < 10000)
         INSERT INTO authority SELECT n FROM items;
         COMMIT;",
            )
        })
    });
    result.unwrap();
    assert_eq!(
        sites,
        [
            WAL_BASE_SYNC,
            "sqlite.strict.wal.device-sync",
            "durability.device-flush"
        ]
    );
    let count: i64 = db
        .checked(|db| db.query_row("SELECT COUNT(*) FROM authority", [], |row| row.get(0)))
        .unwrap();
    assert_eq!(count, 10_000);
    let (checkpoint, sites) = capture(None, || {
        db.checked(|db| {
            db.query_row("PRAGMA wal_checkpoint(FULL)", [], |row| {
                Ok((
                    row.get::<_, i32>(0)?,
                    row.get::<_, i32>(1)?,
                    row.get::<_, i32>(2)?,
                ))
            })
        })
    });
    let (busy, wal, done) = checkpoint.unwrap();
    assert_eq!(busy, 0);
    assert!(wal > 0);
    assert_eq!(wal, done);
    let wal_fence = occurrence(&sites, "sqlite.strict.wal.device-sync");
    let db_fence = occurrence(&sites, DB_DEVICE_SYNC);
    assert!(wal_fence < db_fence);
    assert_eq!(
        sites
            .iter()
            .filter(|&&site| site == "durability.device-flush")
            .count(),
        2,
        "{sites:?}"
    );
}

#[test]
fn strict_sqlite_busy_checkpoint_does_not_poison_authority() {
    let (_temp, db) = fixture();
    insert(&db).unwrap();
    let peer = StrictDatabase(db.enrolled.clone()).open().unwrap();
    peer.checked(|db| db.execute_batch("BEGIN")).unwrap();
    let pinned: i64 = peer
        .checked(|db| db.query_row("SELECT COUNT(*) FROM authority", [], |row| row.get(0)))
        .unwrap();
    insert(&db).unwrap();
    db.checked(|db| db.busy_timeout(std::time::Duration::ZERO))
        .unwrap();
    let result: (i32, i32, i32) = db
        .checked(|db| {
            db.query_row("PRAGMA wal_checkpoint(FULL)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
        })
        .unwrap();
    assert_eq!(pinned, 1);
    assert_eq!(result.0, 1);
    assert!(result.1 > result.2);
    db.check_status().unwrap();
    peer.rollback().unwrap();
    let result: (i32, i32, i32) = db
        .checked(|db| {
            db.query_row("PRAGMA wal_checkpoint(FULL)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
        })
        .unwrap();
    assert_eq!(result.0, 0);
    assert_eq!(result.1, result.2);
}

#[test]
fn strict_sqlite_enrolled_name_is_not_an_open_grant() {
    let (temp, db) = fixture();
    let attempted = rusqlite::Connection::open_with_flags_and_vfs(
        temp.path().join("authority.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        super::VFS_NAME,
    );
    expect_code(attempted.map(drop), ffi::SQLITE_CANTOPEN);
    assert_eq!(insert(&db).unwrap(), 1);
}

#[test]
fn strict_sqlite_refuses_a_replaced_wal_at_sync() {
    let (temp, db) = fixture();
    insert(&db).unwrap();
    let wal = temp.path().join("authority.db-wal");
    let displaced = temp.path().join("held-wal");
    std::fs::rename(&wal, &displaced).unwrap();
    std::fs::write(&wal, b"replacement is not this connection's WAL").unwrap();
    let replacement = std::fs::read(&wal).unwrap();
    let (result, sites) = capture(None, || insert(&db));
    expect_code(result, ffi::SQLITE_IOERR_FSYNC);
    assert!(!sites.contains(&WAL_BASE_SYNC));
    assert_eq!(std::fs::read(&wal).unwrap(), replacement);
    assert!(displaced.exists());
}

#[test]
fn strict_sqlite_latches_checkpoint_file_size_error_even_after_commit() {
    let (temp, db) = fixture();
    db.checked(|db| db.execute_batch("PRAGMA wal_autocheckpoint=1"))
        .unwrap();
    let mut raw_commit_returned_ok = false;
    INJECT_CHECKPOINT_SIZE.set(true);
    let (result, sites) = capture(None, || {
        db.checked(|db| {
            let result = db.execute("INSERT INTO authority VALUES (42)", []);
            raw_commit_returned_ok = result.is_ok();
            result
        })
    });
    INJECT_CHECKPOINT_SIZE.set(false);
    assert!(raw_commit_returned_ok);
    expect_code(result, ffi::SQLITE_IOERR_FSTAT);
    assert!(!sites.contains(&DB_DEVICE_SYNC));
    expect_code(db.close(), ffi::SQLITE_IOERR_FSTAT);
    assert!(
        std::fs::metadata(temp.path().join("authority.db-wal"))
            .unwrap()
            .len()
            > 32
    );
}
