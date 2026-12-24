//! Which of a packed store's files hold it, for copying a store nothing writes to
//! (see [`crate::RepositoryDirectory::files`]).

use std::path::{Component, Path};

use super::catalog::{
    BULK_FILE_PREFIX, CATALOG_LOCK_FILE, CATALOGS_DIRECTORY, LOCATOR_FILE, NEXT_ACTIVE_FILE,
    REPACK_INTENT_FILE, SEGMENTS_DIRECTORY, SESSION_FILE, is_temporary_file_name,
};
use super::settlement::PROVISIONAL_FILE;
use super::store::RETIRED_DIRECTORY;

const PACKED_DIRECTORY: &str = "packed";
const LOOSE_OBJECTS_DIRECTORY: &str = "loose-objects";
const LOOSE_CONTENT_DIRECTORY: &str = "loose-content";
const CONTENT_GENERATIONS_DIRECTORY: &str = "content-generations";
/// The content generation the store last read whole, and its temporary file.
pub(super) const CONTENT_GENERATION_CHECK_FILE: &str = "checked";
pub(super) const CONTENT_GENERATION_CHECK_PARTIAL: &str = "checked.partial";
/// The suffix of a loose write's temporary file (`.{id}.{pid}.tmp`).
const LOOSE_TEMPORARY_SUFFIX: &str = ".tmp";

/// What a copy of a packed store does with one of its files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StoreFile {
    /// Written once and never changed: a sealed segment, a catalog snapshot, a loose
    /// object or blob, a content generation's file.
    Immutable,
    /// Replaced or appended to as the store is written (the catalog head, the active
    /// segment), and anything this module does not know, which is copied to be safe.
    Mutable,
    /// Not the store's state: its lock, the marker of an open session, the record that
    /// its files are not synced (a copy has its own), the locator index (rebuilt when
    /// the copy is opened), the record of its last content check (its file times do not
    /// carry over), and the temporary and unpublished files opening a store removes, among
    /// them what a sweep removed that pinned readers can still read.
    Skipped,
}

/// The file at `relative`, a path under the store's directory.
pub(crate) fn classify(relative: &Path) -> StoreFile {
    let Some(names) = relative
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return StoreFile::Mutable;
    };
    match names.as_slice() {
        [RETIRED_DIRECTORY, ..] => StoreFile::Skipped,
        [PACKED_DIRECTORY, name] if is_packed_leftover(name) => StoreFile::Skipped,
        [PACKED_DIRECTORY, SEGMENTS_DIRECTORY, name]
            if is_temporary_file_name(name) || name.starts_with(BULK_FILE_PREFIX) =>
        {
            StoreFile::Skipped
        }
        [PACKED_DIRECTORY, SEGMENTS_DIRECTORY | CATALOGS_DIRECTORY, _] => StoreFile::Immutable,
        [LOOSE_OBJECTS_DIRECTORY | LOOSE_CONTENT_DIRECTORY, .., name]
            if name.ends_with(LOOSE_TEMPORARY_SUFFIX) =>
        {
            StoreFile::Skipped
        }
        [
            CONTENT_GENERATIONS_DIRECTORY,
            CONTENT_GENERATION_CHECK_FILE | CONTENT_GENERATION_CHECK_PARTIAL,
        ] => StoreFile::Skipped,
        [
            LOOSE_OBJECTS_DIRECTORY | LOOSE_CONTENT_DIRECTORY | CONTENT_GENERATIONS_DIRECTORY,
            ..,
        ] => StoreFile::Immutable,
        _ => StoreFile::Mutable,
    }
}

/// Never admit local SQLite state or an unfinished repack as wire payload.
pub(crate) fn is_reserved_copy_file(relative: &Path) -> bool {
    let mut relative = relative.iter().map(|part| part.to_str());
    if !relative
        .next()
        .flatten()
        .is_some_and(|part| part.eq_ignore_ascii_case(PACKED_DIRECTORY))
    {
        return false;
    }
    // Reject descendants too: a bundle must not reserve those leaf names by
    // causing the stage's copy cursor to create a directory in their place.
    relative.next().flatten().is_some_and(|leaf| {
        // APFS may resolve a case alias to the same leaf. Check only the ASCII
        // reserved prefix instead of allocating a normalized path per file.
        leaf.eq_ignore_ascii_case(REPACK_INTENT_FILE)
            || leaf.eq_ignore_ascii_case(PROVISIONAL_FILE)
            || leaf
                .as_bytes()
                .get(..LOCATOR_FILE.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(LOCATOR_FILE.as_bytes()))
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn require_copied_locator(
    storage: &crate::directory_fs::Directory,
) -> std::io::Result<()> {
    use std::{ffi::OsStr, io};

    let packed = storage.child(OsStr::new(PACKED_DIRECTORY))?;
    if packed.contains(OsStr::new(super::catalog::STAGED_LOCATOR_MARKER))? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "installed network contains an unfinished locator rebuild",
        ));
    }
    // Closing another descriptor to this inode can drop the process's SQLite
    // POSIX locks. Check the held directory entry without opening the file.
    match packed.private_file_len(OsStr::new(LOCATOR_FILE))? {
        None => return Err(rustix::io::Errno::NOENT.into()),
        Some(0) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "installed network contains an empty locator",
            ));
        }
        Some(_) => {}
    }
    crate::network_bundle::verify_child(storage, PACKED_DIRECTORY, &packed)
}

/// Whether `name`, in the catalog's directory, is something other than its state.
fn is_packed_leftover(name: &str) -> bool {
    name == CATALOG_LOCK_FILE
        || name == SESSION_FILE
        || name == NEXT_ACTIVE_FILE
        || name == PROVISIONAL_FILE
        || name.starts_with(LOCATOR_FILE)
        || is_temporary_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_rejects_empty_locator() {
        use std::{ffi::OsStr, io::ErrorKind};

        let root = tempfile::tempdir().unwrap();
        let storage = crate::directory_fs::Directory::open(root.path()).unwrap();
        storage.mkdir(OsStr::new(PACKED_DIRECTORY)).unwrap();
        let packed = storage.child(OsStr::new(PACKED_DIRECTORY)).unwrap();
        packed.create_file(OsStr::new(LOCATOR_FILE)).unwrap();
        assert_eq!(
            require_copied_locator(&storage).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_preserves_live_locator_posix_locks() {
        use rusqlite::{Connection, ErrorCode, OpenFlags};
        use std::{ffi::OsStr, process::Command, time::Duration};

        const TEST: &str = "packed::files::tests::resume_preserves_live_locator_posix_locks";
        const PROBE_PATH: &str = "WHEAT_TEST_COPIED_LOCATOR_LOCK_PROBE";
        const EXPECT_BUSY: &str = "WHEAT_TEST_COPIED_LOCATOR_EXPECT_BUSY";
        // Use a rollback journal: its write reservation lives on the main
        // database inode, not on the WAL's shared-memory file.
        let open = |path: &Path, flags| {
            let db = Connection::open_with_flags_and_vfs(path, flags, "unix-posix").unwrap();
            db.busy_timeout(Duration::ZERO).unwrap();
            db
        };
        if let Some(path) = std::env::var_os(PROBE_PATH) {
            let db = open(Path::new(&path), OpenFlags::SQLITE_OPEN_READ_WRITE);
            let attempted = db.execute_batch("BEGIN IMMEDIATE");
            if std::env::var_os(EXPECT_BUSY).as_deref() == Some(OsStr::new("1")) {
                let error =
                    attempted.expect_err("acquired a write lock held by a live transaction");
                assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
            } else {
                attempted.unwrap();
                db.execute_batch("ROLLBACK").unwrap();
            }
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let storage = crate::directory_fs::Directory::open(root.path()).unwrap();
        storage.mkdir(OsStr::new(PACKED_DIRECTORY)).unwrap();
        let locator = root.path().join(PACKED_DIRECTORY).join(LOCATOR_FILE);
        let db = open(
            &locator,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        );
        db.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE fixture (value INTEGER);")
            .unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();

        let probe = |phase, expect_busy| {
            // A separate process checks the kernel lock, not SQLite's local
            // bookkeeping about locks this process still thinks it owns.
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(PROBE_PATH, &locator)
                .env(EXPECT_BUSY, if expect_busy { "1" } else { "0" })
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{phase}: lock probe {}\n{stdout}\n{}",
                child.status,
                String::from_utf8_lossy(&child.stderr)
            );
        };
        probe("before locator validation", true);
        require_copied_locator(&storage).unwrap();
        probe("after locator validation", true);
        db.execute_batch("ROLLBACK").unwrap();
        probe("after rollback", false);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_rejects_linked_locators_and_unfinished_builds() {
        use std::{ffi::OsStr, fs, io::ErrorKind, os::unix::fs::symlink};

        let root = tempfile::tempdir().unwrap();
        let storage = crate::directory_fs::Directory::open(root.path()).unwrap();
        storage.mkdir(OsStr::new(PACKED_DIRECTORY)).unwrap();
        let packed = storage.child(OsStr::new(PACKED_DIRECTORY)).unwrap();
        let locator = root.path().join(PACKED_DIRECTORY).join(LOCATOR_FILE);
        assert_eq!(
            require_copied_locator(&storage).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        packed.mkdir(OsStr::new(LOCATOR_FILE)).unwrap();
        assert_eq!(
            require_copied_locator(&storage).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        fs::remove_dir(&locator).unwrap();

        let referent = root.path().join("locator-referent");
        fs::write(&referent, b"nonempty locator fixture").unwrap();
        symlink(&referent, &locator).unwrap();
        assert!(require_copied_locator(&storage).is_err());
        fs::remove_file(&locator).unwrap();

        fs::write(&locator, b"nonempty locator fixture").unwrap();
        require_copied_locator(&storage).unwrap();

        let alias = root.path().join("locator-alias");
        fs::hard_link(&locator, &alias).unwrap();
        let linked = require_copied_locator(&storage);
        fs::remove_file(alias).unwrap();
        let marker = root
            .path()
            .join(PACKED_DIRECTORY)
            .join(super::super::catalog::STAGED_LOCATOR_MARKER);
        fs::write(&marker, b"untouched").unwrap();
        let unfinished = require_copied_locator(&storage);
        assert_eq!(fs::read(marker).unwrap(), b"untouched");
        assert_eq!(linked.unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(unfinished.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn local_authority_is_never_wire_payload() {
        for path in [
            "packed/catalog-locator.sqlite3",
            "PACKED/CATALOG-LOCATOR.SQLITE3-wal",
            "packed/catalog-locator.sqlite3-shm/child",
            "packed/catalog-locator.sqlite3-journal",
            "packed/repack.intent",
            "packed/REPACK.INTENT/child",
        ] {
            assert!(is_reserved_copy_file(Path::new(path)), "{path}");
        }
        for path in [
            "packed/catalog.head",
            "loose-content/catalog-locator.sqlite3",
        ] {
            assert!(!is_reserved_copy_file(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn files_are_classified_by_where_they_are() {
        for (path, expected) in [
            ("packed/catalog.head", StoreFile::Mutable),
            ("packed/active.segment", StoreFile::Mutable),
            ("packed/repack.intent", StoreFile::Mutable),
            ("packed/segments/3-0-ab.segment", StoreFile::Immutable),
            ("packed/catalog/3-ab.catalog", StoreFile::Immutable),
            ("loose-objects/ab/cdef", StoreFile::Immutable),
            ("loose-content/ab/cdef", StoreFile::Immutable),
            ("content-generations/2/pack", StoreFile::Immutable),
            ("content-generations/checked", StoreFile::Skipped),
            ("content-generations/checked.partial", StoreFile::Skipped),
            ("packed/catalog.lock", StoreFile::Skipped),
            ("packed/catalog.session", StoreFile::Skipped),
            ("packed/catalog-locator.sqlite3", StoreFile::Skipped),
            ("packed/catalog-locator.sqlite3-wal", StoreFile::Skipped),
            ("packed/active.segment.next", StoreFile::Skipped),
            ("packed/.tmpAb12Cd", StoreFile::Skipped),
            ("packed/segments/.tmpAb12Cd", StoreFile::Skipped),
            ("packed/segments/bulk-4.segment", StoreFile::Skipped),
            ("loose-content/ab/.cdef.42.tmp", StoreFile::Skipped),
            ("retired/sweep-Ab12Cd/ab/cdef", StoreFile::Skipped),
            ("something-new", StoreFile::Mutable),
        ] {
            assert_eq!(classify(Path::new(path)), expected, "{path}");
        }
    }
}
