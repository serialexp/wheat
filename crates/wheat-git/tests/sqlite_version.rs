//! The WAL engine version is a durability prerequisite independent of the journal.

#[test]
fn bundled_sqlite_has_the_upstream_wal_reset_fix() {
    let sqlite = rusqlite::version_number();
    assert!(
        sqlite >= 3_051_003,
        "bundled SQLite {} still lacks the WAL reset fix",
        rusqlite::version()
    );
}
