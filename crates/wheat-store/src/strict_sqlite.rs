//! Checked SQLite durability for authoritative Darwin databases.
//!
//! The SQLite connection owns its DB descriptor and locks. A separate sibling
//! witness and held directory cover the device and namespace boundaries.

mod vfs;

use std::{
    cell::Cell,
    ffi::{CStr, CString, OsStr},
    fs::File,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, LockResult, Mutex, OnceLock, Weak,
        atomic::{AtomicI32, Ordering},
    },
};

use rusqlite::{Connection, OpenFlags, config::DbConfig, ffi};

use crate::{PrivateDirectory, durability, publication_fault};

const VFS_NAME: &CStr = c"wheat-darwin-durable";

// sqlite3_open_v2 is synchronous. A pathname alone doesn't grant another
// strict main-db open, even while another connection has that name enrolled.
thread_local! {
    static OPENING: Cell<*const Database> = const { Cell::new(std::ptr::null()) };
}

struct OpenGrant(*const Database);
impl Drop for OpenGrant {
    fn drop(&mut self) {
        OPENING.set(self.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Database,
    Journal,
    Wal,
    Shm,
}

impl Kind {
    const ALL: [Self; 4] = [Self::Database, Self::Journal, Self::Wal, Self::Shm];

    fn suffix(self) -> &'static str {
        match self {
            Self::Database => "",
            Self::Journal => "-journal",
            Self::Wal => "-wal",
            Self::Shm => "-shm",
        }
    }

    fn sync_sites(self) -> [&'static str; 3] {
        match self {
            Self::Database => [
                "sqlite.strict.database.base-sync",
                "sqlite.strict.database.directory-sync",
                "sqlite.strict.database.device-sync",
            ],
            Self::Journal => [
                "sqlite.strict.journal.base-sync",
                "sqlite.strict.journal.directory-sync",
                "sqlite.strict.journal.device-sync",
            ],
            Self::Wal => [
                "sqlite.strict.wal.base-sync",
                "sqlite.strict.wal.directory-sync",
                "sqlite.strict.wal.device-sync",
            ],
            Self::Shm => unreachable!("SHM is a derived index, not an SQLite file handle"),
        }
    }
}

// One registration per cooperatively locked database, not per connection. The
// registry is consulted only on enroll/open/delete, never on page reads/writes
// or xSync. Arc handles retain the capability during the last delegated close.
struct Database {
    parent_path: PathBuf,
    parent: File,
    witness: File,
    device: u64,
    witness_inode: u64,
    names: [CString; 4],
    leaves: [CString; 4],
    error: AtomicI32,
    io_gate: Mutex<()>,
}

fn registry() -> &'static Mutex<Vec<Weak<Database>>> {
    static LIVE: OnceLock<Mutex<Vec<Weak<Database>>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(Vec::new()))
}

fn unpoison<T>(lock: LockResult<T>) -> T {
    lock.unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Database {
    fn name(&self, kind: Kind) -> &CStr {
        &self.names[kind as usize]
    }

    fn verify_parent(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let live = PrivateDirectory::open(&self.parent_path, false)?;
        let live = live.held().file().metadata()?;
        let parent = self.parent.metadata()?;
        if (live.dev(), live.ino()) != (parent.dev(), parent.ino()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SQLite pathname no longer names its enrolled parent",
            ));
        }
        Ok(())
    }

    fn leaf_inode(&self, kind: Kind, required: bool) -> io::Result<Option<u64>> {
        use rustix::fs::{AtFlags, FileType};
        let stat = match rustix::fs::statat(
            &self.parent,
            &self.leaves[kind as usize],
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => stat,
            Err(rustix::io::Errno::NOENT) if !required => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if stat.st_dev as u64 != self.device {
            return Err(io::Error::new(
                io::ErrorKind::CrossesDevices,
                "SQLite file is not on its enrolled device",
            ));
        }
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_nlink != 1
            || stat.st_ino == self.witness_inode
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SQLite file is not a distinct private regular leaf",
            ));
        }
        Ok(Some(stat.st_ino))
    }

    fn verify_leaf(&self, kind: Kind, required: bool) -> io::Result<()> {
        self.leaf_inode(kind, required).map(|_| ())
    }

    fn lookup(name: &CStr) -> Option<(Arc<Self>, Kind)> {
        let live = unpoison(registry().lock());
        live.iter().filter_map(Weak::upgrade).find_map(|db| {
            Kind::ALL
                .into_iter()
                .find(|&kind| db.name(kind) == name)
                .map(|kind| (db, kind))
        })
    }

    fn status(&self) -> i32 {
        self.error.load(Ordering::Acquire)
    }

    fn latch(&self, rc: i32) -> i32 {
        if rc != ffi::SQLITE_OK {
            let _ = self.error.compare_exchange(
                ffi::SQLITE_OK,
                rc,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        rc
    }

    /// Serialize authorizing sync and namespace retirement among peers. Do not
    /// take this gate around SQL or SQLite locking: SQLite orders those itself.
    fn checked_io(&self, op: impl FnOnce() -> i32) -> i32 {
        let _gate = unpoison(self.io_gate.lock());
        let latched = self.status();
        if latched != ffi::SQLITE_OK {
            return latched;
        }
        let rc = vfs::protect(|| self.latch(ffi::SQLITE_IOERR), op);
        if rc != ffi::SQLITE_IOERR_DELETE_NOENT {
            self.latch(rc);
        }
        let latched = self.status();
        if latched != ffi::SQLITE_OK {
            latched
        } else {
            rc
        }
    }

    fn barrier(
        &self,
        directory: bool,
        directory_site: &'static str,
        device_site: &'static str,
    ) -> i32 {
        if directory
            && publication_fault::before(directory_site)
                .and_then(|()| durability::fsync(&self.parent))
                .is_err()
        {
            return ffi::SQLITE_IOERR_DIR_FSYNC;
        }
        let latched = self.status();
        if latched != ffi::SQLITE_OK {
            return latched;
        }
        #[cfg(test)]
        tests::cut_before_device_sync(device_site);
        let result = publication_fault::before(device_site)
            .and_then(|()| durability::full_sync(&self.witness));
        tracing::trace!(
            site = device_site,
            device = self.device,
            witness_inode = self.witness_inode,
            errno = result.as_ref().err().and_then(io::Error::raw_os_error),
            success = result.is_ok(),
            "strict SQLite device sync"
        );
        if result.is_err() {
            return ffi::SQLITE_IOERR_FSYNC;
        }
        ffi::SQLITE_OK
    }
}

/// An enrolled database with a cooperatively locked parent/leaf namespace.
/// The witness must be the already exclusively locked, separate lock file.
/// All Wheat users of that database, including deferred opens, must obey the
/// same cooperative lock protocol. An unrelated process opening the database
/// through the stock VFS is not enrolled or protected.
pub struct StrictDatabase(Arc<Database>);

impl StrictDatabase {
    pub fn new(
        parent: &PrivateDirectory,
        parent_path: &Path,
        name: &OsStr,
        witness: &File,
    ) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        if Path::new(name).file_name() != Some(name) || !parent_path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid strict SQLite pathname",
            ));
        }
        let parent_path = PrivateDirectory::dependency_path(parent_path).into_owned();
        parent.verify_path(&parent_path)?;
        let parent = parent.held().file().try_clone()?;
        let parent_meta = parent.metadata()?;
        let witness_meta = witness.metadata()?;
        if !witness_meta.is_file()
            || witness_meta.nlink() != 1
            || witness_meta.dev() != parent_meta.dev()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "strict SQLite requires a private same-volume witness",
            ));
        }
        let named = |kind: Kind| -> io::Result<(CString, CString)> {
            let mut leaf = name.to_os_string();
            leaf.push(kind.suffix());
            Ok((
                CString::new(parent_path.join(&leaf).as_os_str().as_bytes())?,
                CString::new(leaf.as_bytes())?,
            ))
        };
        let [
            (db, db_leaf),
            (journal, journal_leaf),
            (wal, wal_leaf),
            (shm, shm_leaf),
        ] = [
            named(Kind::Database)?,
            named(Kind::Journal)?,
            named(Kind::Wal)?,
            named(Kind::Shm)?,
        ];
        let db = Arc::new(Database {
            parent_path,
            parent,
            witness: witness.try_clone()?,
            device: parent_meta.dev(),
            witness_inode: witness_meta.ino(),
            names: [db, journal, wal, shm],
            leaves: [db_leaf, journal_leaf, wal_leaf, shm_leaf],
            error: AtomicI32::new(ffi::SQLITE_OK),
            io_gate: Mutex::new(()),
        });
        for kind in Kind::ALL {
            db.verify_leaf(kind, false)?;
        }
        let mut live = unpoison(registry().lock());
        live.retain(|entry| entry.strong_count() != 0);
        if live
            .iter()
            .filter_map(Weak::upgrade)
            .any(|other| db.names.iter().any(|name| other.names.contains(name)))
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "strict SQLite names already enrolled",
            ));
        }
        live.push(Arc::downgrade(&db));
        Ok(Self(db))
    }

    pub fn open(&self) -> rusqlite::Result<StrictConnection> {
        self.open_with_creation(true)
    }

    /// Opens an enrolled database without permission to synthesize a missing main file.
    pub fn open_existing(&self) -> rusqlite::Result<StrictConnection> {
        check(self.0.status())?;
        // An existing-only probe may legitimately find no main. Check it
        // through the held parent before entering the VFS mutation gate, so
        // definite absence is not latched as an authorizing I/O failure.
        // The no-CREATE VFS open still checks the leaf again at the handoff.
        let main_exists = self.0.leaf_inode(Kind::Database, false);
        check(if matches!(main_exists, Ok(Some(_))) {
            ffi::SQLITE_OK
        } else {
            ffi::SQLITE_CANTOPEN
        })?;
        self.open_with_creation(false)
    }

    fn open_with_creation(&self, create: bool) -> rusqlite::Result<StrictConnection> {
        check(self.0.status())?;
        check(vfs::register())?;
        let path = Path::new(OsStr::from_bytes(self.0.name(Kind::Database).to_bytes()));
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE;
        if create {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        let grant = OpenGrant(OPENING.replace(Arc::as_ptr(&self.0)));
        let opened = Connection::open_with_flags_and_vfs(path, flags, VFS_NAME);
        drop(grant);
        check(self.0.status())?;
        let db = opened?;
        let conn = StrictConnection {
            db: Some(db),
            enrolled: Arc::clone(&self.0),
        };
        conn.checked(|db| {
            if !db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)? {
                return check(ffi::SQLITE_MISUSE);
            }
            for pragma in ["fullfsync", "checkpoint_fullfsync"] {
                db.pragma_update(None, pragma, false)?;
                if db.pragma_query_value(None, pragma, |row| row.get::<_, i32>(0))? != 0 {
                    return check(ffi::SQLITE_MISUSE);
                }
            }
            Ok(())
        })?;
        Ok(conn)
    }
}

fn check(rc: i32) -> rusqlite::Result<()> {
    if rc == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(rusqlite::Error::SqliteFailure(ffi::Error::new(rc), None))
    }
}

pub struct StrictConnection {
    db: Option<Connection>,
    enrolled: Arc<Database>,
}

impl StrictConnection {
    /// Check for the first durability failure reported by any peer.
    pub fn check_status(&self) -> rusqlite::Result<()> {
        check(self.enrolled.status())
    }

    /// Execute one SQL operation, rejecting a failure suppressed by SQLite.
    /// Do not return a statement, row iterator or unchecked connection. The
    /// closure is trusted Wheat code: it must not attach another database,
    /// switch out of WAL after setup, or disable synchronous writes.
    pub fn checked<T>(
        &self,
        operation: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        self.check_status()?;
        let result = operation(self.db.as_ref().expect("live connection"));
        self.check_status()?;
        result
    }

    /// Permit SQLite's normal last-close checkpoint after checked adoption.
    /// Connections that failed initialization leave WAL evidence untouched.
    pub fn enable_checkpoint_on_close(&self) -> rusqlite::Result<()> {
        self.checked(|db| {
            if db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)? {
                return check(ffi::SQLITE_MISUSE);
            }
            Ok(())
        })
    }

    /// Rollback is cleanup, allowed even when the connection is poisoned.
    pub fn rollback(&self) -> rusqlite::Result<()> {
        let db = self.db.as_ref().expect("live connection");
        if !db.is_autocommit() {
            db.execute_batch("ROLLBACK")?;
        }
        check(self.enrolled.status())
    }

    /// Close while checking for a checkpoint or WAL deletion error SQLite
    /// may have suppressed during shutdown.
    pub fn close(mut self) -> rusqlite::Result<()> {
        self.close_inner()
    }

    fn close_inner(&mut self) -> rusqlite::Result<()> {
        let Some(db) = self.db.take() else {
            return Ok(());
        };
        if self.enrolled.status() != ffi::SQLITE_OK {
            // Even if SQLite fails to set the flag (older engine, unexpected
            // error), the poisoned VFS still refuses sync and retirement.
            let config = db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
            if !matches!(config, Ok(true)) {
                tracing::error!(
                    ?config,
                    "failed to disable poisoned SQLite close checkpoint"
                );
            }
        }
        db.close().map_err(|(_, error)| error)?;
        check(self.enrolled.status())
    }
}

impl Drop for StrictConnection {
    fn drop(&mut self) {
        if let Err(error) = self.close_inner() {
            tracing::debug!(
                ?error,
                "strict SQLite connection closed with a durability error"
            );
        }
    }
}

#[cfg(test)]
mod tests;
