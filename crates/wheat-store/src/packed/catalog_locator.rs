//! SQLite policy for the two connections to one packed locator.

use super::{CatalogError, LOCATOR_FILE, LOCATOR_FILES, SCHEMA, SCHEMA_VERSION};
#[cfg(target_os = "macos")]
use super::{
    LOCATOR_WAL_FILE,
    loose_index::{checked, decode_pending_key, validate_pending_length},
    read_locator_checkpoint,
};
#[cfg(target_os = "macos")]
use crate::strict_sqlite::{StrictConnection, StrictDatabase};
use crate::{Durability, PrivateDirectory};
use rusqlite::Connection;
#[cfg(target_os = "macos")]
use std::cell::Cell;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::fs::File;
use std::{
    ffi::OsStr,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(in crate::packed) struct LocatorConnection {
    db: Option<Backend>,
    /// This latch lives until after both connections dropped under the catalog lock.
    clean: Option<Arc<AtomicBool>>,
    #[cfg(target_os = "macos")]
    budget: Option<WalBudget>,
}

#[cfg(target_os = "macos")]
struct WalBudget {
    root: Arc<PrivateDirectory>,
    limit: u64,
    retry: Cell<bool>,
    failed: Cell<bool>,
}

// SQLite normally checkpoints passively at 1000 pages (~4 MiB for its
// default page size). Keep that hook, but a succession of brief overlapping
// readers can prevent WAL restart; defend disk usage at a real reader gap.
// Observe at checked commits, not per row. Once blocked, only work already
// admitted may finish (e.g. the next seal leg or an owned loose settlement).
// The threshold is a trigger, not a byte cap on one transaction or continuation.
#[cfg(target_os = "macos")]
const WAL_HIGH_WATER_BYTES: u64 = 16 * 1024 * 1024;

enum Backend {
    Stock(Connection),
    #[cfg(target_os = "macos")]
    Strict(StrictConnection),
}

pub(in crate::packed) enum Synchronous {
    Off,
    Normal,
    Full,
}

impl LocatorConnection {
    fn new(db: Backend) -> Self {
        Self {
            db: Some(db),
            clean: None,
            #[cfg(target_os = "macos")]
            budget: None,
        }
    }

    fn backend(&self) -> &Backend {
        self.db.as_ref().expect("live locator")
    }

    pub(super) fn track_close(
        &mut self,
        clean: &Arc<AtomicBool>,
        primary: Option<&Arc<PrivateDirectory>>,
    ) {
        self.clean = Some(Arc::clone(clean));
        #[cfg(target_os = "macos")]
        if self.is_strict() {
            self.budget = primary.map(|root| WalBudget {
                root: Arc::clone(root),
                limit: WAL_HIGH_WATER_BYTES,
                retry: Cell::new(false),
                failed: Cell::new(false),
            });
        }
        #[cfg(not(target_os = "macos"))]
        let _ = primary;
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn test_wal_high_water(&mut self, limit: u64) {
        self.budget.as_mut().unwrap().limit = limit;
    }

    pub(super) fn wal_budget_pending(&self) -> bool {
        #[cfg(target_os = "macos")]
        return self
            .budget
            .as_ref()
            .is_some_and(|budget| budget.retry.get());
        #[cfg(not(target_os = "macos"))]
        false
    }

    pub(super) fn retry_wal_budget(&self) -> Result<(), CatalogError> {
        if self.wal_budget_pending() {
            self.enforce_wal_budget()?;
        }
        Ok(())
    }

    pub(super) fn enforce_wal_budget(&self) -> Result<(), CatalogError> {
        #[cfg(target_os = "macos")]
        if let Some(budget) = &self.budget {
            if budget.failed.get() {
                return Err(CatalogError::Poisoned);
            }
            budget.retry.set(true);
            let measure_and_checkpoint = || {
                let bytes = budget
                    .root
                    .regular_file_len(OsStr::new(LOCATOR_WAL_FILE))?
                    .unwrap_or(0);
                if bytes > budget.limit {
                    crate::publication_fault::before("packed.locator.wal-high-water")?;
                    checkpoint(self, "PRAGMA wal_checkpoint(TRUNCATE)")?;
                }
                Ok(())
            };
            let result = measure_and_checkpoint();
            if let Err(error) = &result {
                // A live external reader can cause BUSY, not a durability
                // failure; retry before accepting another transaction.
                if !super::is_wal_budget_busy(error) {
                    budget.failed.set(true);
                    if let Some(clean) = &self.clean {
                        clean.store(false, Ordering::Relaxed);
                    }
                }
            } else {
                budget.retry.set(false);
            }
            result?;
        }
        Ok(())
    }

    pub(in crate::packed) fn checked<T>(
        &self,
        operation: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        match self.backend() {
            Backend::Stock(db) => operation(db),
            #[cfg(target_os = "macos")]
            Backend::Strict(db) => db.checked(operation),
        }
    }

    pub(in crate::packed) fn check_status(&self) -> rusqlite::Result<()> {
        match self.backend() {
            Backend::Stock(_) => Ok(()),
            #[cfg(target_os = "macos")]
            Backend::Strict(db) => db.check_status(),
        }
    }

    pub(super) fn is_strict(&self) -> bool {
        match self.backend() {
            Backend::Stock(_) => false,
            #[cfg(target_os = "macos")]
            Backend::Strict(_) => true,
        }
    }

    pub(in crate::packed) fn set_synchronous(
        &self,
        level: Synchronous,
    ) -> Result<(), CatalogError> {
        let (name, expected) = match level {
            Synchronous::Off => ("OFF", 0),
            Synchronous::Normal => ("NORMAL", 1),
            Synchronous::Full => ("FULL", 2),
        };
        self.checked(|db| db.pragma_update(None, "synchronous", name))?;
        if self.is_strict() {
            let actual: i32 =
                self.checked(|db| db.pragma_query_value(None, "synchronous", |row| row.get(0)))?;
            if actual != expected {
                return Err(CatalogError::Corrupt("locator synchronous policy"));
            }
        }
        Ok(())
    }

    /// Results only escape after a checked COMMIT. On error (including a
    /// suppressed VFS error), rollback if SQLite is still transactional.
    pub(in crate::packed) fn transaction<T>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T, CatalogError>,
    ) -> Result<T, CatalogError> {
        self.transaction_with_commit(operation, |_| {})
    }

    /// Hand off checked commit ownership before observing fallible WAL
    /// housekeeping. Only this transaction's result can authorize settlement.
    pub(in crate::packed) fn transaction_with_commit<T>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T, CatalogError>,
        on_commit: impl FnOnce(&T),
    ) -> Result<T, CatalogError> {
        struct Rollback<'a> {
            index: &'a LocatorConnection,
            armed: bool,
        }
        impl Drop for Rollback<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let result = match self.index.backend() {
                    Backend::Stock(db) if !db.is_autocommit() => db.execute_batch("ROLLBACK"),
                    Backend::Stock(_) => Ok(()),
                    #[cfg(target_os = "macos")]
                    Backend::Strict(db) => db.rollback(),
                };
                if let Err(error) = result {
                    tracing::debug!(?error, "locator rollback after a failed transaction");
                }
            }
        }
        let mut rollback = Rollback {
            index: self,
            armed: true,
        };
        self.checked(|db| db.execute_batch("BEGIN DEFERRED"))?;
        let value = operation(self)?;
        self.checked(|db| db.execute_batch("COMMIT"))?;
        rollback.armed = false;
        on_commit(&value);
        self.observe_committed_write()?;
        Ok(value)
    }

    /// A blocked housekeeping checkpoint is not a failed COMMIT. Its debt
    /// gates new operations, never the already-admitted continuation of `T`.
    fn observe_committed_write(&self) -> Result<(), CatalogError> {
        #[cfg(target_os = "macos")]
        if let Some(budget) = &self.budget
            && !budget.retry.get()
            && let Err(error) = self.enforce_wal_budget()
            && !super::is_wal_budget_busy(&error)
        {
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn close(mut self) -> Result<(), CatalogError> {
        self.close_inner()
    }

    fn close_inner(&mut self) -> Result<(), CatalogError> {
        let Some(db) = self.db.take() else {
            return Ok(());
        };
        let result = match db {
            Backend::Stock(db) => db.close().map_err(|(_, error)| error),
            #[cfg(target_os = "macos")]
            Backend::Strict(db) => {
                if self
                    .budget
                    .as_ref()
                    .is_some_and(|budget| budget.retry.get())
                    && let Some(clean) = &self.clean
                {
                    // Drop is not an admission or a retry. Retain the marker
                    // that makes reopen check/adopt a WAL we leave in place.
                    clean.store(false, Ordering::Relaxed);
                }
                // Both peers opted out before the first SQL on open. Arm only
                // the last peer, only after successful construction and while
                // no catalog failure needs its WAL left in place.
                let arm = if self
                    .budget
                    .as_ref()
                    .is_some_and(|budget| !budget.retry.get())
                    && !std::thread::panicking()
                    && self
                        .clean
                        .as_ref()
                        .is_some_and(|clean| clean.load(Ordering::Relaxed))
                {
                    db.enable_checkpoint_on_close()
                } else {
                    Ok(())
                };
                let closed = db.close();
                arm.and(closed)
            }
        };
        if (result.is_err() || std::thread::panicking())
            && let Some(clean) = &self.clean
        {
            clean.store(false, Ordering::Relaxed);
        }
        Ok(result?)
    }
}

impl Drop for LocatorConnection {
    fn drop(&mut self) {
        if let Err(error) = self.close_inner() {
            tracing::debug!(?error, "locator drop retained unclean session evidence");
        }
    }
}

pub(super) fn open_stock_locator(
    directory: &PrivateDirectory,
    parent: &Path,
    durability: Durability,
    check: bool,
) -> Result<(LocatorConnection, LocatorConnection), CatalogError> {
    let open_index = |check| -> Result<_, CatalogError> {
        let (index, created) = connect_stock(directory, parent, durability)?;
        initialize_stock(&index, check)?;
        Ok((index, created))
    };
    let (index, created) = match open_index(check) {
        Ok(result) => result,
        // Stock backend only. Strict durable opens never discard the locator or
        // sidecars: they may hold the only record of a pending loose mutation.
        Err(CatalogError::Database(_) | CatalogError::Corrupt(_)) => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            directory.verify_path(parent)?;
            validate_index_files(directory, parent)?;
            for name in LOCATOR_FILES {
                match directory.unlink(OsStr::new(name)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            (open_index(false)?.0, true)
        }
        Err(error) => return Err(error),
    };
    if created && durability == Durability::Durable {
        directory.sync()?;
    }
    let (append_index, _) = connect_stock(directory, parent, durability)?;
    Ok((index, append_index))
}

#[cfg(target_os = "macos")]
pub(super) fn open_strict(
    directory: &PrivateDirectory,
    parent: &Path,
    lock: &File,
    check: bool,
    create: bool,
) -> Result<(LocatorConnection, LocatorConnection), CatalogError> {
    let absolute = std::path::absolute(parent)?;
    directory.verify_path(&absolute)?;
    let existed = validate_index_files(directory, &absolute)?;
    let wal = directory.has_private_file(OsStr::new(LOCATOR_WAL_FILE))?;
    if existed && directory.has_private_file(OsStr::new(LOCATOR_FILES[1]))? {
        return Err(CatalogError::Corrupt(
            "unexpected established locator rollback journal",
        ));
    }
    if create {
        for leaf in LOCATOR_FILES {
            if directory.has_private_file(OsStr::new(leaf))? {
                return Err(CatalogError::Corrupt(
                    "fresh locator database or sidecar already exists",
                ));
            }
        }
    } else if !existed {
        return Err(super::missing_locator_error(directory)?);
    }
    let name = OsStr::new(LOCATOR_FILE);
    if create {
        // SQLite's ordinary CREATE is not exclusive. Reserve this leaf with
        // the held directory before enrollment, and close our descriptor
        // before SQLite can acquire any POSIX locks on the inode.
        let reserved = directory.create_read_write(name)?;
        directory.verify_private_file(name, &reserved)?;
        drop(reserved);
    }
    let database = StrictDatabase::new(directory, &absolute, name, lock)?;
    let index = LocatorConnection::new(Backend::Strict(database.open_existing()?));
    match (create, schema_version(&index)?) {
        (true, 0)
            if !index.checked(|db| {
                db.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_schema)", [], |row| {
                    row.get::<_, bool>(0)
                })
            })? =>
        {
            configure(&index, Durability::Durable)?;
            index.set_synchronous(Synchronous::Full)?;
            index.transaction(|index| Ok(index.checked(|db| db.execute_batch(SCHEMA))?))?;
            index.set_synchronous(Synchronous::Normal)?;
        }
        (false, SCHEMA_VERSION) => {
            require_wal_mode(&index, "PRAGMA journal_mode")?;
            configure_connection(&index, Durability::Durable)?;
        }
        _ => return Err(CatalogError::Corrupt("locator schema version")),
    }
    // Reject invalid typed checkpoint/schema before allowing any physical
    // recovery. A valid but stale checkpoint is derived and can be rebuilt.
    let (_, loose_recorded) = read_locator_checkpoint(&index)?;
    validate_pending_loose(&index, loose_recorded)?;
    if check {
        check_integrity(&index)?;
    }
    if check || wal {
        // A previous base xSync failure can leave dirty WAL host buffers. A
        // device drain alone is not adoption: let SQLite sync and backfill a
        // complete WAL snapshot before any recovered pending row can authorize
        // namespace changes. A checkpoint that works only partially is BUSY.
        checkpoint(&index, "PRAGMA wal_checkpoint(FULL)")?;
        crate::publication_fault::before("packed.locator.adoption")?;
        // Also cover a previous failure after backfill or unlink, when no WAL
        // work remains but the namespace can still be awaiting a device drain.
        let barrier = crate::PublicationBarrier::new("store.packed-locator.adoption", lock)?;
        barrier.sync_private_directory(directory)?;
        barrier.finish()?.acknowledge();
    }
    let append_index = LocatorConnection::new(Backend::Strict(database.open_existing()?));
    configure_connection(&append_index, Durability::Durable)?;
    Ok((index, append_index))
}

#[cfg(target_os = "macos")]
pub(super) const PENDING_LOOSE_PREFLIGHT: &str =
    "SELECT kind,digest,length FROM loose_file INDEXED BY loose_file_pending WHERE pending=1";

#[cfg(target_os = "macos")]
fn validate_pending_loose(
    index: &LocatorConnection,
    loose_recorded: bool,
) -> Result<(), CatalogError> {
    // Refuse a missing partial index rather than scanning settled rows. Only
    // pending entries are visited, with at most one primary lookup per length.
    checked(index, |db| {
        let mut query = db.prepare(PENDING_LOOSE_PREFLIGHT)?;
        let mut rows = query.query([])?;
        if !loose_recorded {
            // Bootstrap replaces the loose ledger without replaying intents.
            // If any intent exists, preserve it rather than treating it as fresh.
            return if rows.next()?.is_some() {
                Err(CatalogError::Corrupt(
                    "pending intents in unrecorded loose ledger",
                ))
            } else {
                Ok(())
            };
        }
        while let Some(row) = rows.next()? {
            decode_pending_key(row)?;
            validate_pending_length(row)?;
        }
        Ok(())
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn checkpoint(index: &LocatorConnection, sql: &str) -> Result<(), CatalogError> {
    let (busy, log, synced): (i64, i64, i64) = index
        .checked(|db| db.query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))))?;
    if busy != 0 || log != synced {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        )
        .into());
    }
    if log < 0 {
        return Err(CatalogError::Corrupt("locator checkpoint did not use WAL"));
    }
    Ok(())
}

/// Open one fresh connection for a private copy, without any ordinary schema
/// initialization or recovery. The caller publishes the schema and every row
/// in the same transaction.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn open_staged_locator(
    directory: &PrivateDirectory,
    path: &Path,
    lock: &File,
) -> Result<LocatorConnection, CatalogError> {
    directory.verify_path(path)?;
    for name in LOCATOR_FILES {
        if directory.has_private_file(OsStr::new(name))? {
            return Err(CatalogError::Corrupt("copied locator database or sidecar"));
        }
    }
    #[cfg(target_os = "macos")]
    let index = {
        let path = std::path::absolute(path)?;
        let database = StrictDatabase::new(directory, &path, OsStr::new(LOCATOR_FILE), lock)?;
        let index = LocatorConnection::new(Backend::Strict(database.open()?));
        configure(&index, Durability::Durable)?;
        index
    };
    #[cfg(target_os = "linux")]
    let index = {
        let _ = lock;
        connect_stock(directory, path, Durability::Durable)?.0
    };
    index.set_synchronous(Synchronous::Full)?;
    let (mode, synchronous): (String, i64) = index.checked(|db| {
        Ok((
            db.pragma_query_value(None, "journal_mode", |row| row.get(0))?,
            db.pragma_query_value(None, "synchronous", |row| row.get(0))?,
        ))
    })?;
    if mode != "wal" || synchronous != 2 {
        return Err(CatalogError::Corrupt("staged locator requires FULL WAL"));
    }
    index.checked(|db| {
        db.execute_batch(
            "PRAGMA wal_autocheckpoint=0; PRAGMA temp_store=FILE; \
                          PRAGMA temp.cache_size=-8192;",
        )
    })?;
    Ok(index)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn finish_staged_locator(index: LocatorConnection) -> Result<(), CatalogError> {
    checkpoint(&index, "PRAGMA wal_checkpoint(TRUNCATE)")?;
    // The explicit checked checkpoint already backfilled the database. Let
    // SQLite close the last connection normally to retire its empty sidecars,
    // surfacing errors via the strict VFS latch (not through manual unlink).
    #[cfg(target_os = "macos")]
    if let Backend::Strict(db) = index.backend() {
        db.enable_checkpoint_on_close()?;
    }
    index.close()
}

fn schema_version(connection: &LocatorConnection) -> Result<i64, CatalogError> {
    Ok(connection.checked(|db| db.pragma_query_value(None, "user_version", |row| row.get(0)))?)
}

fn initialize_stock(connection: &LocatorConnection, check: bool) -> Result<(), CatalogError> {
    match schema_version(connection)? {
        0 => connection.checked(|db| db.execute_batch(SCHEMA))?,
        SCHEMA_VERSION => {}
        _ => return Err(CatalogError::Corrupt("locator schema version")),
    }
    if check {
        check_integrity(connection)?;
    }
    Ok(())
}

fn check_integrity(connection: &LocatorConnection) -> Result<(), CatalogError> {
    #[cfg(test)]
    super::TEST_LOCATOR_CHECKS.set(super::TEST_LOCATOR_CHECKS.get() + 1);
    let integrity: String = tracing::debug_span!("locator_quick_check").in_scope(|| {
        connection.checked(|db| db.query_row("PRAGMA quick_check", [], |row| row.get(0)))
    })?;
    if integrity != "ok" {
        return Err(CatalogError::Corrupt("locator database integrity"));
    }
    Ok(())
}

fn require_wal_mode(index: &LocatorConnection, pragma: &str) -> Result<(), CatalogError> {
    let mode: String = index.checked(|db| db.query_row(pragma, [], |row| row.get(0)))?;
    if mode != "wal" {
        return Err(CatalogError::Corrupt("locator did not enter WAL mode"));
    }
    Ok(())
}

fn configure(index: &LocatorConnection, durability: Durability) -> Result<(), CatalogError> {
    if index.is_strict() {
        require_wal_mode(index, "PRAGMA journal_mode=WAL")?;
    } else {
        index.checked(|db| db.pragma_update(None, "journal_mode", "WAL"))?;
    }
    configure_connection(index, durability)
}

fn configure_connection(
    index: &LocatorConnection,
    durability: Durability,
) -> Result<(), CatalogError> {
    index.checked(|db| db.pragma_update(None, "foreign_keys", "ON"))?;
    // Ordinary locator commits are derived. Loose intents override this for
    // their own batched transactions only; deferred temp catalogs stay stock.
    index.set_synchronous(match durability {
        Durability::Durable => Synchronous::Normal,
        Durability::Deferred => Synchronous::Off,
    })?;
    index.checked(|db| db.pragma_update(None, "temp_store", "MEMORY"))?;
    index.checked(|db| db.pragma_update(None, "cache_size", -8192))?;
    Ok(())
}

/// Validate the exact entries SQLite may use. The result is whether the main
/// file is already present. Other targets retain the pathname backend.
fn validate_index_files(directory: &PrivateDirectory, parent: &Path) -> io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let _ = parent;
        let main_exists = directory.has_private_file(OsStr::new(LOCATOR_FILE))?;
        for name in &LOCATOR_FILES[1..] {
            directory.has_private_file(OsStr::new(name))?;
        }
        Ok(main_exists)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = directory;
        Ok(parent.join(LOCATOR_FILE).exists())
    }
}

fn connect_stock(
    directory: &PrivateDirectory,
    parent: &Path,
    durability: Durability,
) -> Result<(LocatorConnection, bool), CatalogError> {
    let existed = validate_index_files(directory, parent)?;
    use rusqlite::OpenFlags;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (parent, flags) = {
        let sqlite_parent = PrivateDirectory::dependency_path(parent);
        directory.verify_path(&sqlite_parent)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        (sqlite_parent, flags)
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (parent, flags) = (parent, OpenFlags::default());
    let connection = Connection::open_with_flags(parent.join(LOCATOR_FILE), flags)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        directory.verify_path(&parent)?;
        if !validate_index_files(directory, &parent)? {
            return Err(
                io::Error::new(io::ErrorKind::NotFound, "locator vanished during open").into(),
            );
        }
    }
    let index = LocatorConnection::new(Backend::Stock(connection));
    configure(&index, durability)?;
    Ok((index, !existed))
}
