//! Durable, local scratch state for a bounded Git import.
//!
//! This journal is resumability state, not authority for the immutable objects it names.
//! Callers must durably write and verify those objects before calling [`ImportJournal::complete`].

use std::{
    cell::Cell,
    collections::HashSet,
    fs::File,
    io,
    path::{Path, PathBuf},
};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, StatementStatus, TransactionBehavior, params,
};
use thiserror::Error;
use wheat_core::{ApplicationId, ChangeId, ContentId, RevisionId, ViewId};
use wheat_store::{PrivateDirectory, publication_fault};

// Version 2 introduces crash-durable prepared mappings; version 3 pins how Git LFS
// pointers are treated and records each LFS object's expansion; version 4 records
// seeded mappings; version 5 keeps each commit's unmet parents and the missing
// parents as trigger-maintained scheduling state. Prototype journals are
// deliberately not migrated: callers must restart from the pinned source snapshot.
const FORMAT_VERSION: i64 = 5;

#[derive(Debug, Error)]
pub enum JournalError {
    #[error("import journal I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("import journal SQLite operation failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("journal belongs to a different source snapshot or format version")]
    SnapshotMismatch,
    #[error("journal is already owned by another importer: {0}")]
    AlreadyOwned(PathBuf),
    #[error("work item is not present in the journal")]
    UnknownWork,
    #[error("work item has incomplete parents")]
    IncompleteParents,
    #[error("work item was already completed with different native IDs")]
    ConflictingCompletion,
    #[error("journal contains an invalid {0}")]
    Corrupt(&'static str),
    #[error("journal was staged with Git LFS policy {journal:?}, not {requested:?}")]
    LfsPolicyMismatch {
        journal: LfsPolicy,
        requested: LfsPolicy,
    },
    #[error("seeded commit {oid} does not build on the view its first parent was seeded with")]
    SeedParentView { oid: String },
}

/// Whether opening a journal requires it to be bound to the caller's snapshot.
enum Identity<'a> {
    Exact(&'a [u8]),
    /// Any snapshot of this format: a rollover re-pins it.
    AnySnapshot,
}

/// How an import treats Git LFS pointers. A journal is bound to one policy for its
/// whole life, so an import resumed with another one is refused rather than mixing
/// expanded and literal pointers in one history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LfsPolicy {
    /// Every pointer is stored as the file it is in Git.
    Literal,
    /// Pointers are expanded into the objects they name. With `allow_missing`, a
    /// pointer whose object is missing is kept as it is; without, it fails the import.
    Expand { allow_missing: bool },
}

impl LfsPolicy {
    fn code(self) -> i64 {
        match self {
            Self::Literal => 0,
            Self::Expand {
                allow_missing: false,
            } => 1,
            Self::Expand {
                allow_missing: true,
            } => 2,
        }
    }

    fn from_code(code: i64) -> Option<Self> {
        Some(match code {
            0 => Self::Literal,
            1 => Self::Expand {
                allow_missing: false,
            },
            2 => Self::Expand {
                allow_missing: true,
            },
            _ => return None,
        })
    }
}

/// What an import made of one Git LFS object, by SHA-256 and size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LfsDecision {
    /// Expanded, and stored as this content.
    Expanded(ContentId),
    /// Missing when it was asked for, so its pointers are kept as they are.
    Missing,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingWork {
    pub oid: Vec<u8>,
    /// Source parent OIDs in their original order (including non-first parents).
    pub parents: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeResult {
    pub change_id: ChangeId,
    pub revision_id: RevisionId,
    pub view_id: ViewId,
    pub application_id: ApplicationId,
}

/// An exclusively-owned journal. Dropping it releases the process lock.
pub struct ImportJournal {
    connection: Connection,
    _ownership: File,
    _directory: PrivateDirectory,
    /// SQLite virtual-machine steps spent finding work; see [`Self::scheduling_steps`].
    scheduling_steps: Cell<u64>,
}

impl ImportJournal {
    /// Opens or creates a journal bound to exactly the caller's canonical snapshot bytes.
    pub fn open(path: impl AsRef<Path>, source_snapshot: &[u8]) -> Result<Self, JournalError> {
        Self::open_with_durability(path, Identity::Exact(source_snapshot), true)
            .map(|(journal, _)| journal)
    }

    /// Opens an existing journal of this format whatever snapshot it is bound to, and
    /// returns that snapshot, for [`Self::begin_rollover`] to re-pin. A journal that does
    /// not exist yet is created bound to `source_snapshot`.
    pub fn open_for_rollover(
        path: impl AsRef<Path>,
        source_snapshot: &[u8],
    ) -> Result<(Self, Vec<u8>), JournalError> {
        let (journal, bound) = Self::open_with_durability(path, Identity::AnySnapshot, true)?;
        match bound {
            Some(bound) => Ok((journal, bound)),
            None => {
                publication_fault::before("git.journal.sqlite-bind-rollover-snapshot")?;
                journal.connection.execute(
                    "INSERT INTO journal_identity(singleton, format_version, source_snapshot) VALUES (1, ?1, ?2)",
                    params![FORMAT_VERSION, source_snapshot],
                )?;
                Ok((journal, source_snapshot.to_vec()))
            }
        }
    }

    /// Opens disposable journal state for an isolated atomic import.
    ///
    /// A crash may lose any or all progress; callers must restart the import.
    pub fn open_deferred(
        path: impl AsRef<Path>,
        source_snapshot: &[u8],
    ) -> Result<Self, JournalError> {
        Self::open_with_durability(path, Identity::Exact(source_snapshot), false)
            .map(|(journal, _)| journal)
    }

    /// Opens the journal; returns the snapshot it was already bound to, if any. Under
    /// [`Identity::Exact`] a new journal is bound to the snapshot here.
    fn open_with_durability(
        path: impl AsRef<Path>,
        identity: Identity<'_>,
        durable: bool,
    ) -> Result<(Self, Option<Vec<u8>>), JournalError> {
        let path = path.as_ref();
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "missing journal filename")
        })?;
        let lock_path = path.with_extension("lock");
        let lock_name = lock_path.file_name().expect("journal has a filename");
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // An absolute path cannot be interpreted as a SQLite URI or a special
        // database name, even by a SQLite build with URI handling enabled.
        let parent = std::path::absolute(parent)?;
        let directory = PrivateDirectory::provision_without_sync(&parent)?;
        if durable {
            // An earlier attempt might have made the directory visible but failed
            // to sync its name. Verify durability even when mkdir is unnecessary.
            directory.sync_ancestors()?;
        }
        let ownership = directory.lock_file(lock_name)?;
        match ownership.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(JournalError::AlreadyOwned(lock_path));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }

        let connection = connect(&directory, &parent, name)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.pragma_update(None, "synchronous", if durable { "FULL" } else { "OFF" })?;
        // These are Wheat-controlled SQLite handoffs, not hooks inside its VFS.
        publication_fault::before("git.journal.sqlite-enable-wal")?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        publication_fault::before("git.journal.sqlite-schema")?;
        connection.execute_batch(include_str!("journal/schema.sql"))?;

        let bound = connection
            .query_row(
                "SELECT format_version, source_snapshot FROM journal_identity WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        let bound = match (bound, identity) {
            (None, Identity::Exact(source_snapshot)) => {
                publication_fault::before("git.journal.sqlite-bind-snapshot")?;
                connection.execute(
                    "INSERT INTO journal_identity(singleton, format_version, source_snapshot) VALUES (1, ?1, ?2)",
                    params![FORMAT_VERSION, source_snapshot],
                )?;
                None
            }
            (None, Identity::AnySnapshot) => None,
            (Some((version, snapshot)), Identity::Exact(source_snapshot))
                if version == FORMAT_VERSION && snapshot == source_snapshot =>
            {
                Some(snapshot)
            }
            (Some((version, snapshot)), Identity::AnySnapshot) if version == FORMAT_VERSION => {
                Some(snapshot)
            }
            (Some(_), _) => return Err(JournalError::SnapshotMismatch),
        };

        Ok((
            Self {
                connection,
                _ownership: ownership,
                _directory: directory,
                scheduling_steps: Cell::new(0),
            },
            bound,
        ))
    }

    /// Persistently adds source commits. Re-adding an identical item is idempotent.
    pub fn add_pending(&mut self, oid: &[u8], parents: &[Vec<u8>]) -> Result<(), JournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        insert_pending(&transaction, oid, parents)?;
        transaction.commit()?;
        Ok(())
    }

    /// Whether `oid` is work of this journal, in any state.
    pub fn contains(&self, oid: &[u8]) -> Result<bool, JournalError> {
        Ok(contains(&self.connection, oid)?)
    }

    /// Whether any mapping of this journal was seeded rather than staged here.
    pub fn is_seeded(&self) -> Result<bool, JournalError> {
        Ok(self
            .connection
            .query_row("SELECT EXISTS (SELECT 1 FROM seeded_work)", [], |row| {
                row.get(0)
            })?)
    }

    /// Seeded mappings still waiting for their first parent to be seeded.
    pub fn unfinished_seeds(&self) -> Result<usize, JournalError> {
        let count: i64 =
            self.connection
                .query_row("SELECT COUNT(*) FROM seed_open", [], |row| row.get(0))?;
        usize::try_from(count).map_err(|_| JournalError::Corrupt("seed count"))
    }

    /// Starts re-pinning the journal to a new source snapshot; see [`JournalRollover`].
    pub fn begin_rollover(&mut self) -> Result<JournalRollover<'_>, JournalError> {
        self.connection.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TEMP TABLE rollover_tip (oid BLOB PRIMARY KEY) WITHOUT ROWID;",
        )?;
        Ok(JournalRollover {
            connection: &self.connection,
            finished: false,
        })
    }

    /// Starts seeding completed mappings; see [`JournalSeeding`].
    pub fn begin_seeding(&mut self) -> Result<JournalSeeding<'_>, JournalError> {
        self.connection.execute_batch("BEGIN IMMEDIATE")?;
        Ok(JournalSeeding {
            connection: &self.connection,
            finished: false,
        })
    }

    /// Returns at most `limit` pending commits whose every parent has a completed
    /// or prepared mapping. Prepared parents allow one bounded write batch to
    /// advance through dependent commits without claiming they are durable yet.
    /// Ordering is stable insertion order, while parent order is retained separately.
    ///
    /// `unmet_parents` is kept by the schema's triggers, so this reads the front of the
    /// `work_ready` index; it skips only the commits prepared in the current group.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn ready(&self, limit: usize) -> Result<Vec<PendingWork>, JournalError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare_cached(
            "SELECT w.oid FROM work w WHERE w.status = 0 AND w.unmet_parents = 0 \
             AND NOT EXISTS (SELECT 1 FROM prepared_work prepared WHERE prepared.oid = w.oid) \
             ORDER BY w.sequence LIMIT ?1",
        )?;
        let oids = statement
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| row.get(0))?
            .collect::<Result<Vec<Vec<u8>>, _>>()?;
        self.count_steps(&mut statement);
        drop(statement);
        oids.into_iter()
            .map(|oid| {
                Ok(PendingWork {
                    parents: parents_for(&self.connection, &oid)?,
                    oid,
                })
            })
            .collect()
    }

    pub fn result(&self, oid: &[u8]) -> Result<Option<NativeResult>, JournalError> {
        self.connection
            .query_row(
                "SELECT change_id, revision_id, view_id, application_id FROM work WHERE oid = ?1 AND status = 1",
                [oid],
                |row| decode_result(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?),
            )
            .optional()
            .map_err(JournalError::from)
    }

    /// Returns a mapping usable while staging, including an unpromoted prepared mapping.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn mapping(&self, oid: &[u8]) -> Result<Option<NativeResult>, JournalError> {
        if let Some(result) = self.result(oid)? {
            return Ok(Some(result));
        }
        self.connection
            .query_row(
                "SELECT change_id, revision_id, view_id, application_id FROM prepared_work WHERE oid = ?1",
                [oid],
                |row| decode_result(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?),
            )
            .optional()
            .map_err(JournalError::from)
    }

    /// The content the Git blob `oid` was stored as, by [`Self::record_blob_content`].
    pub fn blob_content(
        &self,
        oid: &[u8],
        symlink: bool,
    ) -> Result<Option<ContentId>, JournalError> {
        self.connection
            .prepare_cached("SELECT content FROM blob_content WHERE oid = ?1 AND symlink = ?2")?
            .query_row(params![oid, symlink], |row| {
                array(row.get(0)?, "content ID").map(ContentId::from_digest)
            })
            .optional()
            .map_err(JournalError::from)
    }

    /// Records that the Git blob `oid` is stored as `content`: as a symlink target when
    /// `symlink`, else as a file, whose text is canonicalized.
    pub fn record_blob_content(
        &self,
        oid: &[u8],
        symlink: bool,
        content: ContentId,
    ) -> Result<(), JournalError> {
        self.connection
            .prepare_cached(
                "INSERT OR REPLACE INTO blob_content(oid, symlink, content) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![oid, symlink, content.as_bytes().as_slice()])?;
        Ok(())
    }

    /// Binds the journal to `policy` on first use; afterwards refuses any other.
    pub fn bind_lfs_policy(&self, policy: LfsPolicy) -> Result<(), JournalError> {
        self.connection.execute(
            "INSERT OR IGNORE INTO lfs_policy(singleton, policy) VALUES (1, ?1)",
            [policy.code()],
        )?;
        let code: i64 = self.connection.query_row(
            "SELECT policy FROM lfs_policy WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        let journal = LfsPolicy::from_code(code).ok_or(JournalError::Corrupt("LFS policy"))?;
        if journal != policy {
            return Err(JournalError::LfsPolicyMismatch {
                journal,
                requested: policy,
            });
        }
        Ok(())
    }

    /// What the import made of the LFS object `oid` of `size` bytes, by
    /// [`Self::record_lfs_object`].
    pub fn lfs_object(
        &self,
        oid: &[u8; 32],
        size: u64,
    ) -> Result<Option<LfsDecision>, JournalError> {
        let size = i64::try_from(size).map_err(|_| JournalError::Corrupt("LFS object size"))?;
        self.connection
            .prepare_cached("SELECT content FROM lfs_object WHERE oid = ?1 AND size = ?2")?
            .query_row(params![oid.as_slice(), size], |row| {
                row.get::<_, Option<Vec<u8>>>(0)
            })
            .optional()?
            .map(|content| match content {
                Some(content) => array(content, "LFS object content ID")
                    .map(|digest| LfsDecision::Expanded(ContentId::from_digest(digest))),
                None => Ok(LfsDecision::Missing),
            })
            .transpose()
            .map_err(JournalError::from)
    }

    /// Records what the import made of the LFS object `oid` of `size` bytes, so every
    /// later pointer to it, on either side of a commit, is the same value.
    pub fn record_lfs_object(
        &self,
        oid: &[u8; 32],
        size: u64,
        decision: LfsDecision,
    ) -> Result<(), JournalError> {
        let size = i64::try_from(size).map_err(|_| JournalError::Corrupt("LFS object size"))?;
        let content = match decision {
            LfsDecision::Expanded(content) => Some(content.as_bytes().to_vec()),
            LfsDecision::Missing => None,
        };
        self.connection
            .prepare_cached(
                "INSERT OR REPLACE INTO lfs_object(oid, size, content) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![oid.as_slice(), size, content])?;
        Ok(())
    }

    /// Bounded prepared mappings awaiting backing-store authentication.
    pub fn prepared(&self, limit: usize) -> Result<Vec<(Vec<u8>, NativeResult)>, JournalError> {
        let mut statement = self.connection.prepare(
            "SELECT prepared.oid, prepared.change_id, prepared.revision_id, prepared.view_id, prepared.application_id \
             FROM prepared_work prepared JOIN work ON work.oid = prepared.oid \
             ORDER BY work.sequence LIMIT ?1",
        )?;
        Ok(statement
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
                Ok((
                    row.get(0)?,
                    decode_result(row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)?,
                ))
            })?
            .collect::<Result<_, _>>()?)
    }

    /// Returns the source parent OIDs in their original order.
    pub fn parents(&self, oid: &[u8]) -> Result<Vec<Vec<u8>>, JournalError> {
        let exists = self
            .connection
            .query_row("SELECT 1 FROM work WHERE oid = ?1", [oid], |_| Ok(()))
            .optional()?;
        if exists.is_none() {
            return Err(JournalError::UnknownWork);
        }
        Ok(parents_for(&self.connection, oid)?)
    }

    /// Returns a bounded set of parent OIDs referenced by work but not yet discovered.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn missing_parents(&self, limit: usize) -> Result<Vec<Vec<u8>>, JournalError> {
        missing_parents(&self.connection, &self.scheduling_steps, limit)
    }

    /// SQLite virtual-machine steps spent so far by [`Self::ready`] and
    /// [`Self::missing_parents`] (in or out of discovery): the work of finding the next
    /// commit to discover or stage, which a performance contract bounds per call
    /// whatever the journal's size.
    pub fn scheduling_steps(&self) -> u64 {
        self.scheduling_steps.get()
    }

    fn count_steps(&self, statement: &mut rusqlite::CachedStatement<'_>) {
        count_steps(&self.scheduling_steps, statement);
    }

    /// Starts discovering source commits in one SQLite transaction; see
    /// [`JournalDiscovery`].
    pub fn begin_discovery(&mut self) -> Result<JournalDiscovery<'_>, JournalError> {
        self.connection.execute_batch("BEGIN IMMEDIATE")?;
        Ok(JournalDiscovery {
            connection: &self.connection,
            scheduling_steps: &self.scheduling_steps,
            finished: false,
        })
    }

    /// Number of completed and pending work rows, respectively.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn progress(&self) -> Result<(usize, usize), JournalError> {
        let (complete, pending): (i64, i64) =
            self.connection
                .query_row(include_str!("journal/progress.sql"), [], |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?.unwrap_or(0),
                        row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    ))
                })?;
        Ok((
            usize::try_from(complete).map_err(|_| JournalError::Corrupt("completed count"))?,
            usize::try_from(pending).map_err(|_| JournalError::Corrupt("pending count"))?,
        ))
    }

    /// Bounded keyset page of completed mappings, ordered by source OID.
    pub fn completed(
        &self,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, NativeResult)>, JournalError> {
        let mut statement = self
            .connection
            .prepare(include_str!("journal/completed.sql"))?;
        Ok(statement
            .query_map(
                params![after, i64::try_from(limit).unwrap_or(i64::MAX)],
                |row| {
                    Ok((
                        row.get(0)?,
                        decode_result(row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)?,
                    ))
                },
            )?
            .collect::<Result<_, _>>()?)
    }

    /// Starts one SQLite transaction for a bounded group of prepared mappings.
    pub fn begin_preparing(&self) -> Result<(), JournalError> {
        self.connection.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    /// Records a mapping inside the active preparation transaction. It remains
    /// invisible to completed-only APIs until [`Self::complete_many`] promotes it.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn prepare(&self, oid: &[u8], result: NativeResult) -> Result<(), JournalError> {
        let status: Option<i64> = self
            .connection
            .query_row("SELECT status FROM work WHERE oid = ?1", [oid], |row| {
                row.get(0)
            })
            .optional()?;
        match status {
            None => return Err(JournalError::UnknownWork),
            Some(1) => {
                if self.result(oid)? != Some(result) {
                    return Err(JournalError::ConflictingCompletion);
                }
                return Ok(());
            }
            Some(0) => {}
            Some(_) => return Err(JournalError::Corrupt("work status")),
        }
        let incomplete: bool = self.connection.query_row(
            include_str!("journal/incomplete_prepared_parents.sql"),
            [oid],
            |row| row.get(0),
        )?;
        if incomplete {
            return Err(JournalError::IncompleteParents);
        }
        let existing = self.mapping(oid)?;
        if existing.is_some_and(|actual| actual != result) {
            return Err(JournalError::ConflictingCompletion);
        }
        self.connection.execute(
            "INSERT OR IGNORE INTO prepared_work(oid, change_id, revision_id, view_id, application_id) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![oid, result.change_id.as_bytes().as_slice(), result.revision_id.as_bytes().as_slice(), result.view_id.as_bytes().as_slice(), result.application_id.as_bytes().as_slice()],
        )?;
        Ok(())
    }

    /// Durably commits the bounded preparation transaction before object flushing.
    pub fn commit_preparing(&self) -> Result<(), JournalError> {
        publication_fault::before("git.journal.sqlite-commit-preparing")?;
        self.connection.execute_batch("COMMIT")?;
        Ok(())
    }

    /// Abandons an in-progress preparation transaction.
    pub fn rollback_preparing(&self) -> Result<(), JournalError> {
        self.connection.execute_batch("ROLLBACK")?;
        Ok(())
    }

    /// Resets every prepared mapping to ordinary pending work after failed authentication.
    pub fn reset_prepared(&mut self) -> Result<(), JournalError> {
        self.connection.execute("DELETE FROM prepared_work", [])?;
        Ok(())
    }

    /// Atomically promotes the supplied bounded set of prepared mappings.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn complete_many(
        &mut self,
        mappings: &[(Vec<u8>, NativeResult)],
    ) -> Result<(), JournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let promotion_oids = mappings
            .iter()
            .map(|(oid, _)| oid.as_slice())
            .collect::<HashSet<_>>();
        if promotion_oids.len() != mappings.len() {
            return Err(JournalError::Corrupt("duplicate promotion mapping"));
        }
        for (oid, _) in mappings {
            for parent in parents_for(&transaction, oid)? {
                if promotion_oids.contains(parent.as_slice()) {
                    continue;
                }
                let completed = transaction
                    .query_row(
                        "SELECT status = 1 FROM work WHERE oid = ?1",
                        [&parent],
                        |row| row.get::<_, bool>(0),
                    )
                    .optional()?;
                if completed != Some(true) {
                    return Err(JournalError::IncompleteParents);
                }
            }
        }
        for (oid, result) in mappings {
            let status: Option<i64> = transaction
                .query_row("SELECT status FROM work WHERE oid = ?1", [oid], |row| {
                    row.get(0)
                })
                .optional()?;
            match status {
                None => return Err(JournalError::UnknownWork),
                Some(1) => {
                    let actual = transaction.query_row(
                        "SELECT change_id, revision_id, view_id, application_id FROM work WHERE oid = ?1",
                        [oid],
                        |row| decode_result(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?),
                    )?;
                    if actual != *result {
                        return Err(JournalError::ConflictingCompletion);
                    }
                }
                Some(0) => {
                    let prepared = transaction
                        .query_row(
                            "SELECT change_id, revision_id, view_id, application_id FROM prepared_work WHERE oid = ?1",
                            [oid],
                            |row| decode_result(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?),
                        )
                        .optional()?;
                    if prepared != Some(*result) {
                        return Err(JournalError::ConflictingCompletion);
                    }
                    transaction.execute(
                        "UPDATE work SET status = 1, change_id = ?2, revision_id = ?3, view_id = ?4, application_id = ?5 WHERE oid = ?1",
                        params![oid, result.change_id.as_bytes().as_slice(), result.revision_id.as_bytes().as_slice(), result.view_id.as_bytes().as_slice(), result.application_id.as_bytes().as_slice()],
                    )?;
                }
                Some(_) => return Err(JournalError::Corrupt("work status")),
            }
            transaction.execute("DELETE FROM prepared_work WHERE oid = ?1", [oid])?;
        }
        publication_fault::before("git.journal.sqlite-commit-promotion")?;
        transaction.commit()?;
        Ok(())
    }

    /// Atomically checkpoints completion after the caller has written immutable objects.
    /// Repeating the same result is idempotent; a different result is rejected.
    pub fn complete(&mut self, oid: &[u8], result: NativeResult) -> Result<(), JournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status: Option<i64> = transaction
            .query_row("SELECT status FROM work WHERE oid = ?1", [oid], |row| {
                row.get(0)
            })
            .optional()?;
        match status {
            None => return Err(JournalError::UnknownWork),
            Some(1) => {
                let actual = transaction.query_row(
                    "SELECT change_id, revision_id, view_id, application_id FROM work WHERE oid = ?1",
                    [oid],
                    |row| decode_result(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?),
                )?;
                if actual != result {
                    return Err(JournalError::ConflictingCompletion);
                }
            }
            Some(0) => {
                let incomplete: bool = transaction.query_row(
                    include_str!("journal/incomplete_parents.sql"),
                    [oid],
                    |row| row.get(0),
                )?;
                if incomplete {
                    return Err(JournalError::IncompleteParents);
                }
                transaction.execute(
                    "UPDATE work SET status = 1, change_id = ?2, revision_id = ?3, view_id = ?4, application_id = ?5 WHERE oid = ?1",
                    params![oid, result.change_id.as_bytes().as_slice(), result.revision_id.as_bytes().as_slice(), result.view_id.as_bytes().as_slice(), result.application_id.as_bytes().as_slice()],
                )?;
            }
            Some(_) => return Err(JournalError::Corrupt("work status")),
        }
        transaction.commit()?;
        Ok(())
    }
}

/// The stock VFS needs a pathname for the database and later sidecar access.
/// The parent and its entries must remain under cooperative control: the
/// importer lock and handoff checks do not prevent concurrent substitution.
fn connect(
    directory: &PrivateDirectory,
    parent: &Path,
    name: &std::ffi::OsStr,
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

/// Adds `oid` as pending work with its ordered `parents`, inside the caller's
/// transaction. Returns whether it was new; an existing item must have the same parents.
fn insert_pending(
    connection: &Connection,
    oid: &[u8],
    parents: &[Vec<u8>],
) -> Result<bool, JournalError> {
    if contains(connection, oid)? {
        let actual = parents_for(connection, oid)?;
        if actual != parents {
            return Err(JournalError::Corrupt("parent list for duplicate work item"));
        }
        return Ok(false);
    }
    connection
        .prepare_cached("INSERT INTO work(oid, status) VALUES (?1, 0)")?
        .execute([oid])?;
    let mut insert = connection
        .prepare_cached("INSERT INTO work_parent(oid, position, parent_oid) VALUES (?1, ?2, ?3)")?;
    for (position, parent) in parents.iter().enumerate() {
        insert.execute(params![oid, position as i64, parent])?;
    }
    Ok(true)
}

fn contains(connection: &Connection, oid: &[u8]) -> Result<bool, rusqlite::Error> {
    connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM work WHERE oid = ?1)")?
        .query_row([oid], |row| row.get(0))
}

fn completed_result(
    connection: &Connection,
    oid: &[u8],
) -> Result<Option<NativeResult>, rusqlite::Error> {
    connection
        .prepare_cached(
            "SELECT change_id, revision_id, view_id, application_id FROM work WHERE oid = ?1 AND status = 1",
        )?
        .query_row([oid], |row| {
            decode_result(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)
        })
        .optional()
}

fn missing_parents(
    connection: &Connection,
    steps: &Cell<u64>,
    limit: usize,
) -> Result<Vec<Vec<u8>>, JournalError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare_cached(include_str!("journal/missing_parents.sql"))?;
    let missing = statement
        .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    count_steps(steps, &mut statement);
    Ok(missing)
}

fn count_steps(steps: &Cell<u64>, statement: &mut rusqlite::CachedStatement<'_>) {
    let spent = statement.reset_status(StatementStatus::VmStep);
    steps.set(steps.get() + u64::try_from(spent).unwrap_or(0));
}

fn parents_for(connection: &Connection, oid: &[u8]) -> Result<Vec<Vec<u8>>, rusqlite::Error> {
    let mut statement = connection
        .prepare_cached("SELECT parent_oid FROM work_parent WHERE oid = ?1 ORDER BY position")?;
    statement.query_map([oid], |row| row.get(0))?.collect()
}

fn decode_result(
    change: Vec<u8>,
    revision: Vec<u8>,
    view: Vec<u8>,
    application: Vec<u8>,
) -> Result<NativeResult, rusqlite::Error> {
    Ok(NativeResult {
        change_id: ChangeId::from_bytes(array(change, "change ID")?),
        revision_id: RevisionId::from_digest(array(revision, "revision ID")?),
        view_id: ViewId::from_digest(array(view, "view ID")?),
        application_id: ApplicationId::from_digest(array(application, "application ID")?),
    })
}

fn array<const N: usize>(bytes: Vec<u8>, name: &'static str) -> Result<[u8; N], rusqlite::Error> {
    bytes.try_into().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Blob,
            Box::new(io::Error::new(io::ErrorKind::InvalidData, name)),
        )
    })
}

/// Discovery of source commits, in one SQLite transaction: the tips, then pages of
/// [`Self::missing_parents`] added with [`Self::add_pending`], made durable together by
/// [`Self::commit`] rather than one synchronous commit per discovered commit. Dropping
/// it uncommitted rolls the batch back; a later invocation discovers it again.
pub struct JournalDiscovery<'a> {
    connection: &'a Connection,
    scheduling_steps: &'a Cell<u64>,
    finished: bool,
}

impl JournalDiscovery<'_> {
    /// Adds a commit as pending work; returns whether it was new. An existing one must
    /// have the same parents.
    pub fn add_pending(&self, oid: &[u8], parents: &[Vec<u8>]) -> Result<bool, JournalError> {
        insert_pending(self.connection, oid, parents)
    }

    /// At most `limit` parents named by work that are not work yet, including the
    /// commits this discovery added.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn missing_parents(&self, limit: usize) -> Result<Vec<Vec<u8>>, JournalError> {
        missing_parents(self.connection, self.scheduling_steps, limit)
    }

    /// [`ImportJournal::scheduling_steps`], counting this discovery's calls.
    pub fn scheduling_steps(&self) -> u64 {
        self.scheduling_steps.get()
    }

    pub fn commit(mut self) -> Result<(), JournalError> {
        self.connection.execute_batch("COMMIT")?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for JournalDiscovery<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}

/// One rollover of a journal to a new source snapshot, in one SQLite transaction.
///
/// The caller adds the new snapshot's tips with [`Self::add_tip`], discovers every
/// commit reachable from them ([`Self::missing_reachable`], [`Self::add_pending`]),
/// marks what is reachable ([`Self::mark_reachable`]), authenticates the completed
/// mappings it keeps ([`Self::reachable_completed`]) and finishes with
/// [`Self::finish`], which prunes the rest and binds the new snapshot. Dropping it
/// unfinished rolls everything back, so a failure or a crash leaves the journal bound
/// to its old snapshot, as it was.
pub struct JournalRollover<'a> {
    connection: &'a Connection,
    finished: bool,
}

/// What a finished rollover changed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RolloverSummary {
    /// Commits pruned because no tip of the new snapshot reaches them.
    pub pruned: usize,
}

impl JournalRollover<'_> {
    /// Adds a tip of the new snapshot, and the commit as work.
    pub fn add_tip(&self, oid: &[u8], parents: &[Vec<u8>]) -> Result<bool, JournalError> {
        self.connection
            .prepare_cached("INSERT OR IGNORE INTO rollover_tip(oid) VALUES (?1)")?
            .execute([oid])?;
        insert_pending(self.connection, oid, parents)
    }

    /// Adds a commit as pending work; returns whether it was new.
    pub fn add_pending(&self, oid: &[u8], parents: &[Vec<u8>]) -> Result<bool, JournalError> {
        insert_pending(self.connection, oid, parents)
    }

    pub fn contains(&self, oid: &[u8]) -> Result<bool, JournalError> {
        Ok(contains(self.connection, oid)?)
    }

    /// At most `limit` commits a tip reaches through journal parents that are not
    /// journal work yet.
    pub fn missing_reachable(&self, limit: usize) -> Result<Vec<Vec<u8>>, JournalError> {
        let mut statement = self.connection.prepare_cached(
            "WITH RECURSIVE reach(oid) AS (
                 SELECT oid FROM rollover_tip
                 UNION
                 SELECT p.parent_oid FROM work_parent p JOIN reach r ON p.oid = r.oid
             )
             SELECT r.oid FROM reach r
             WHERE NOT EXISTS (SELECT 1 FROM work w WHERE w.oid = r.oid)
             LIMIT ?1",
        )?;
        Ok(statement
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Records every commit a tip reaches; call once discovery is complete.
    pub fn mark_reachable(&self) -> Result<usize, JournalError> {
        self.connection.execute_batch(
            "CREATE TEMP TABLE rollover_reach (oid BLOB PRIMARY KEY) WITHOUT ROWID;
             WITH RECURSIVE reach(oid) AS (
                 SELECT oid FROM rollover_tip
                 UNION
                 SELECT p.parent_oid FROM work_parent p JOIN reach r ON p.oid = r.oid
             )
             INSERT INTO rollover_reach(oid) SELECT oid FROM reach;",
        )?;
        let count: i64 =
            self.connection
                .query_row("SELECT COUNT(*) FROM rollover_reach", [], |row| row.get(0))?;
        usize::try_from(count).map_err(|_| JournalError::Corrupt("reachable count"))
    }

    /// A keyset page, by source OID, of the completed mappings a tip reaches.
    pub fn reachable_completed(
        &self,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, NativeResult)>, JournalError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT w.oid, w.change_id, w.revision_id, w.view_id, w.application_id
             FROM work w JOIN rollover_reach r ON r.oid = w.oid
             WHERE w.status = 1 AND (?1 IS NULL OR w.oid > ?1)
             ORDER BY w.oid LIMIT ?2",
        )?;
        Ok(statement
            .query_map(
                params![after, i64::try_from(limit).unwrap_or(i64::MAX)],
                |row| {
                    Ok((
                        row.get(0)?,
                        decode_result(row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)?,
                    ))
                },
            )?
            .collect::<Result<_, _>>()?)
    }

    /// The source parent OIDs of `oid`, in their original order.
    pub fn parents(&self, oid: &[u8]) -> Result<Vec<Vec<u8>>, JournalError> {
        Ok(parents_for(self.connection, oid)?)
    }

    /// Prunes every commit no tip reaches, with its prepared mapping, binds the journal
    /// to `snapshot`, and commits.
    pub fn finish(mut self, snapshot: &[u8]) -> Result<RolloverSummary, JournalError> {
        let pruned = self.connection.execute(
            "DELETE FROM work WHERE oid NOT IN (SELECT oid FROM rollover_reach)",
            [],
        )?;
        self.connection.execute(
            "UPDATE journal_identity SET source_snapshot = ?1 WHERE singleton = 1",
            [snapshot],
        )?;
        self.connection.execute_batch(
            "DROP TABLE temp.rollover_reach;
             DROP TABLE temp.rollover_tip;
             COMMIT;",
        )?;
        self.finished = true;
        Ok(RolloverSummary { pruned })
    }
}

impl Drop for JournalRollover<'_> {
    fn drop(&mut self) {
        if !self.finished {
            // The temporary tables were created in the transaction, so they go with it.
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}

/// Completed mappings inherited from another import of the same history, written in
/// one SQLite transaction.
///
/// Mappings may arrive in any order. Each is checked against its first parent's view
/// as soon as both are seeded; one whose parent has not been seeded yet stays open (see
/// [`ImportJournal::unfinished_seeds`]). Dropping it uncommitted rolls every mapping of
/// the batch back.
pub struct JournalSeeding<'a> {
    connection: &'a Connection,
    finished: bool,
}

impl JournalSeeding<'_> {
    /// Adds a commit as work, if new; an existing one must have the same parents.
    pub fn add_pending(&self, oid: &[u8], parents: &[Vec<u8>]) -> Result<bool, JournalError> {
        insert_pending(self.connection, oid, parents)
    }

    /// The completed mapping of `oid`, seeded or staged.
    pub fn result(&self, oid: &[u8]) -> Result<Option<NativeResult>, JournalError> {
        Ok(completed_result(self.connection, oid)?)
    }

    /// Completes the pending work `oid` with `result`, whose application builds on
    /// `target_view`. The caller has authenticated `result` itself; this checks it
    /// against its first parent's view, now or when that parent is seeded, and its
    /// seeded children's views against it. Seeding a mapping again is idempotent.
    pub fn complete(
        &self,
        oid: &[u8],
        result: NativeResult,
        target_view: ViewId,
    ) -> Result<(), JournalError> {
        match completed_result(self.connection, oid)? {
            Some(existing) if existing == result => return Ok(()),
            Some(_) => return Err(JournalError::ConflictingCompletion),
            None => {}
        }
        let updated = self
            .connection
            .prepare_cached(
                "UPDATE work SET status = 1, change_id = ?2, revision_id = ?3, view_id = ?4, application_id = ?5 WHERE oid = ?1 AND status = 0",
            )?
            .execute(params![
                oid,
                result.change_id.as_bytes().as_slice(),
                result.revision_id.as_bytes().as_slice(),
                result.view_id.as_bytes().as_slice(),
                result.application_id.as_bytes().as_slice()
            ])?;
        if updated != 1 {
            return Err(JournalError::UnknownWork);
        }
        // A crash-left prepared mapping is only a hint; the seeded one replaces it.
        self.connection
            .prepare_cached("DELETE FROM prepared_work WHERE oid = ?1")?
            .execute([oid])?;
        self.connection
            .prepare_cached("INSERT INTO seeded_work(oid) VALUES (?1)")?
            .execute([oid])?;
        let first_parent = parents_for(self.connection, oid)?.into_iter().next();
        if let Some(parent) = first_parent {
            match completed_result(self.connection, &parent)? {
                Some(parent) if parent.view_id == target_view => {}
                Some(_) => return Err(seed_parent_view(oid)),
                None => {
                    self.connection
                        .prepare_cached("INSERT INTO seed_open(oid, target_view) VALUES (?1, ?2)")?
                        .execute(params![oid, target_view.as_bytes().as_slice()])?;
                }
            }
        }
        // Children seeded before this commit were waiting for its view.
        let waiting = {
            let mut statement = self.connection.prepare_cached(
                "SELECT s.oid, s.target_view FROM seed_open s
                 JOIN work_parent p ON p.oid = s.oid AND p.position = 0
                 WHERE p.parent_oid = ?1",
            )?;
            statement
                .query_map([oid], |row| {
                    Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        for (child, target) in waiting {
            if target != result.view_id.as_bytes() {
                return Err(seed_parent_view(&child));
            }
            self.connection
                .prepare_cached("DELETE FROM seed_open WHERE oid = ?1")?
                .execute([&child])?;
        }
        Ok(())
    }

    pub fn commit(mut self) -> Result<(), JournalError> {
        self.connection.execute_batch("COMMIT")?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for JournalSeeding<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}

fn seed_parent_view(oid: &[u8]) -> JournalError {
    JournalError::SeedParentView {
        oid: oid.iter().map(|byte| format!("{byte:02x}")).collect(),
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn open_in_mode(path: &Path, durable: bool) -> Result<ImportJournal, JournalError> {
        if durable {
            ImportJournal::open(path, b"snapshot")
        } else {
            ImportJournal::open_deferred(path, b"snapshot")
        }
    }

    #[test]
    fn journal_rejects_linked_parent_before_provisioning() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        let link = root.path().join("link");
        symlink(&target, &link).unwrap();
        let path = link.join("missing/import.sqlite");
        for durable in [false, true] {
            assert!(matches!(
                open_in_mode(&path, durable),
                Err(JournalError::Io(_))
            ));
        }
        assert_eq!(fs::read_dir(target).unwrap().count(), 0);
    }

    #[test]
    fn journal_rejects_linked_lock_database_and_sidecars() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("outside");
        fs::write(&target, b"unchanged").unwrap();
        let parent = root.path().join("journal");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("import.sqlite");
        for leaf in [
            "import.lock",
            "import.sqlite",
            "import.sqlite-journal",
            "import.sqlite-wal",
            "import.sqlite-shm",
        ] {
            let entry = parent.join(leaf);
            for hard in [false, true] {
                if hard {
                    fs::hard_link(&target, &entry).unwrap();
                } else {
                    symlink(&target, &entry).unwrap();
                }
                for durable in [false, true] {
                    assert!(
                        matches!(open_in_mode(&path, durable), Err(JournalError::Io(_))),
                        "{leaf}, hard={hard}"
                    );
                    let file_type = fs::symlink_metadata(&entry).unwrap().file_type();
                    assert_eq!(file_type.is_symlink(), !hard);
                    assert_eq!(fs::read(&target).unwrap(), b"unchanged");
                    if entry != path {
                        assert!(!path.exists(), "created database before rejecting {leaf}");
                    }
                }
                fs::remove_file(&entry).unwrap();
            }
        }
    }

    #[test]
    fn journal_refuses_sqlite_handoff_after_parent_replacement() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("journal");
        let held = PrivateDirectory::open(&parent, true).unwrap();
        let original = root.path().join("original");
        fs::rename(&parent, &original).unwrap();
        fs::create_dir(&parent).unwrap();

        assert!(matches!(
            connect(&held, &parent, std::ffi::OsStr::new("import.sqlite")),
            Err(JournalError::Io(_))
        ));
        assert_eq!(fs::read_dir(parent).unwrap().count(), 0);
        assert_eq!(fs::read_dir(original).unwrap().count(), 0);
    }

    #[test]
    fn journal_opens_exact_filename_with_wal_and_requested_durability() {
        let root = tempfile::tempdir().unwrap();
        for (mode, durable, synchronous) in [("durable", true, 2), ("deferred", false, 0)] {
            let path = root.path().join(mode).join("file:import?mode=memory");
            let mut journal = open_in_mode(&path, durable).unwrap();
            let connection = &journal.connection;
            let wal: String = connection
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap();
            assert_eq!(wal, "wal");
            let sync: i64 = connection
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap();
            assert_eq!(sync, synchronous);
            let foreign_keys: i64 = connection
                .pragma_query_value(None, "foreign_keys", |row| row.get(0))
                .unwrap();
            assert_eq!(foreign_keys, 1);
            assert!(path.is_file());
            journal.add_pending(b"commit", &[]).unwrap();
            drop(journal);
            assert!(
                open_in_mode(&path, durable)
                    .unwrap()
                    .contains(b"commit")
                    .unwrap()
            );
        }
    }
}
