#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io;
use std::{ffi::OsStr, fs::File, path::Path};

use rusqlite::{Connection, OpenFlags, Params, Row};
#[cfg(target_os = "macos")]
use wheat_store::strict_sqlite::{StrictConnection, StrictDatabase};
use wheat_store::{PrivateDirectory, publication_fault};

use super::JournalError;

/// All SQL goes through this boundary. A statement or iterator cannot outlive
/// the checked call; checkpoints that SQLite performs implicitly are checked
/// before any SQL result can escape to the importer.
pub(super) enum JournalConnection {
    Stock(Connection),
    #[cfg(target_os = "macos")]
    Strict(StrictConnection),
}

impl JournalConnection {
    pub(super) fn open(
        directory: &PrivateDirectory,
        parent: &Path,
        name: &OsStr,
        witness: &File,
        durable: bool,
    ) -> Result<Self, JournalError> {
        #[cfg(target_os = "macos")]
        if durable {
            let database = StrictDatabase::new(directory, parent, name, witness)?;
            let exists = directory.has_private_file(name)?;
            if !exists {
                // Establish creation provenance against the held directory, not
                // the SQLite pathname or the presence of an old ownership lock.
                // SQLite can delete or reuse sidecars as early as its open call.
                for suffix in ["-journal", "-wal", "-shm"] {
                    let mut sidecar = name.to_os_string();
                    sidecar.push(suffix);
                    if directory.has_private_file(&sidecar)? {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "import journal main file is missing but sidecar {sidecar:?} exists"
                            ),
                        )
                        .into());
                    }
                }
            }
            publication_fault::before("git.journal.sqlite-open")?;
            let connection = if exists {
                // Do not silently create a replacement for a main file that
                // vanishes between the held check and SQLite's pathname open.
                database.open_existing()?
            } else {
                database.open()?
            };
            return Ok(Self::Strict(connection));
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (witness, durable);
        open_stock(directory, parent, name).map(Self::Stock)
    }

    pub(super) fn checked<T>(
        &self,
        operation: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        match self {
            Self::Stock(connection) => operation(connection),
            #[cfg(target_os = "macos")]
            Self::Strict(connection) => connection.checked(operation),
        }
    }

    pub(super) fn execute(&self, sql: &str, params: impl Params) -> rusqlite::Result<usize> {
        self.checked(|db| db.execute(sql, params))
    }

    pub(super) fn execute_batch(&self, sql: &str) -> rusqlite::Result<()> {
        self.checked(|db| db.execute_batch(sql))
    }

    pub(super) fn query_row<T>(
        &self,
        sql: &str,
        params: impl Params,
        map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        self.checked(|db| db.query_row(sql, params, map))
    }

    pub(super) fn execute_cached(&self, sql: &str, params: impl Params) -> rusqlite::Result<usize> {
        self.checked(|db| db.prepare_cached(sql)?.execute(params))
    }

    pub(super) fn strict(&self) -> bool {
        match self {
            Self::Stock(_) => false,
            #[cfg(target_os = "macos")]
            Self::Strict(_) => true,
        }
    }

    pub(super) fn configure(&self, durable: bool) -> Result<(), JournalError> {
        self.checked(|db| db.busy_timeout(std::time::Duration::from_secs(5)))?;
        self.checked(|db| db.pragma_update(None, "foreign_keys", "ON"))?;
        let (policy, expected) = if durable { ("FULL", 2) } else { ("OFF", 0) };
        self.checked(|db| db.pragma_update(None, "synchronous", policy))?;
        publication_fault::before("git.journal.sqlite-enable-wal")?;
        let mode: String = self.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(JournalError::JournalMode(mode));
        }
        let actual: i64 =
            self.checked(|db| db.pragma_query_value(None, "synchronous", |row| row.get(0)))?;
        if actual != expected {
            return Err(JournalError::SynchronousPolicy { expected, actual });
        }
        Ok(())
    }

    /// Recover anything visible after an ambiguous failure before claiming it.
    /// A later witness flush alone cannot write dirty WAL host buffers left
    /// by a failed base xSync. FULL must complete, not just return a row.
    pub(super) fn adopt_wal(&self) -> Result<(), JournalError> {
        if self.strict() {
            let (busy, log, checkpointed): (i64, i64, i64) =
                self.query_row("PRAGMA main.wal_checkpoint(FULL)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            tracing::debug!(busy, log, checkpointed, "import journal WAL adoption");
            // SQLite returns -1/-1 if no database has a WAL to checkpoint.
            if busy != 0 || log != checkpointed || log < -1 {
                return Err(JournalError::AdoptionCheckpoint {
                    busy,
                    log,
                    checkpointed,
                });
            }
        }
        Ok(())
    }

    pub(super) fn enable_checkpoint_on_close(&self) -> rusqlite::Result<()> {
        #[cfg(target_os = "macos")]
        if let Self::Strict(connection) = self {
            return connection.enable_checkpoint_on_close();
        }
        Ok(())
    }

    pub(super) fn close(self) -> rusqlite::Result<()> {
        match self {
            Self::Stock(connection) => connection.close().map_err(|(_, error)| error),
            #[cfg(target_os = "macos")]
            Self::Strict(connection) => connection.close(),
        }
    }

    pub(super) fn begin(&self) -> rusqlite::Result<JournalTransaction<'_>> {
        self.execute_batch("BEGIN IMMEDIATE")?;
        Ok(JournalTransaction {
            connection: self,
            committed: false,
        })
    }

    pub(super) fn rollback(&self) -> rusqlite::Result<()> {
        match self {
            Self::Stock(connection) if !connection.is_autocommit() => {
                connection.execute_batch("ROLLBACK")
            }
            Self::Stock(_) => Ok(()),
            #[cfg(target_os = "macos")]
            Self::Strict(connection) => connection.rollback(),
        }
    }
}

/// Roll back unfinished work, including on an error from checked COMMIT.
/// Rollback never undoes an already-visible (but unacknowledged) commit.
pub(super) struct JournalTransaction<'a> {
    connection: &'a JournalConnection,
    committed: bool,
}

impl<'a> JournalTransaction<'a> {
    pub(super) fn connection(&self) -> &'a JournalConnection {
        self.connection
    }

    pub(super) fn commit(mut self) -> rusqlite::Result<()> {
        self.connection.execute_batch("COMMIT")?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for JournalTransaction<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.connection.rollback();
        }
    }
}

/// The stock VFS needs a pathname for the database and later sidecar access.
/// The parent and its entries must remain under cooperative control: the
/// importer lock and handoff checks do not prevent concurrent substitution.
pub(super) fn open_stock(
    directory: &PrivateDirectory,
    parent: &Path,
    name: &OsStr,
) -> Result<Connection, JournalError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let parent = PrivateDirectory::dependency_path(parent);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let check_entries = || -> io::Result<bool> {
        directory.verify_path(&parent)?;
        let exists = directory.has_private_file(name)?;
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut sidecar = name.to_os_string();
            sidecar.push(suffix);
            directory.has_private_file(&sidecar)?;
        }
        Ok(exists)
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    check_entries()?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = directory;

    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    publication_fault::before("git.journal.sqlite-open")?;
    let connection = Connection::open_with_flags(parent.join(name), flags)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if !check_entries()? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "import journal vanished during open",
        )
        .into());
    }
    Ok(connection)
}
