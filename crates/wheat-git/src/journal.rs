//! Durable, local scratch state for a bounded Git import.
//!
//! This journal is resumability state, not authority for the immutable objects it names.
//! Callers must durably write and verify those objects before calling [`ImportJournal::complete`].

use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use thiserror::Error;
use wheat_core::{ApplicationId, ChangeId, ContentId, RevisionId, ViewId};

// Version 2 introduces crash-durable prepared mappings; version 3 pins how Git LFS
// pointers are treated and records each LFS object's expansion. Prototype journals
// are deliberately not migrated: callers must restart from the pinned source snapshot.
const FORMAT_VERSION: i64 = 3;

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
}

impl ImportJournal {
    /// Opens or creates a journal bound to exactly the caller's canonical snapshot bytes.
    pub fn open(path: impl AsRef<Path>, source_snapshot: &[u8]) -> Result<Self, JournalError> {
        Self::open_with_durability(path, source_snapshot, true)
    }

    /// Opens disposable journal state for an isolated atomic import.
    ///
    /// A crash may lose any or all progress; callers must restart the import.
    pub fn open_deferred(
        path: impl AsRef<Path>,
        source_snapshot: &[u8],
    ) -> Result<Self, JournalError> {
        Self::open_with_durability(path, source_snapshot, false)
    }

    fn open_with_durability(
        path: impl AsRef<Path>,
        source_snapshot: &[u8],
        durable: bool,
    ) -> Result<Self, JournalError> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let lock_path = path.with_extension("lock");
        let ownership = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        match ownership.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(JournalError::AlreadyOwned(lock_path));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }

        let connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.pragma_update(None, "synchronous", if durable { "FULL" } else { "OFF" })?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.execute_batch(include_str!("journal/schema.sql"))?;

        let identity = connection
            .query_row(
                "SELECT format_version, source_snapshot FROM journal_identity WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        match identity {
            None => {
                connection.execute(
                    "INSERT INTO journal_identity(singleton, format_version, source_snapshot) VALUES (1, ?1, ?2)",
                    params![FORMAT_VERSION, source_snapshot],
                )?;
            }
            Some((version, snapshot))
                if version == FORMAT_VERSION && snapshot == source_snapshot => {}
            Some(_) => return Err(JournalError::SnapshotMismatch),
        }

        Ok(Self {
            connection,
            _ownership: ownership,
        })
    }

    /// Persistently adds source commits. Re-adding an identical item is idempotent.
    pub fn add_pending(&mut self, oid: &[u8], parents: &[Vec<u8>]) -> Result<(), JournalError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<i64> = transaction
            .query_row("SELECT 1 FROM work WHERE oid = ?1", [oid], |row| row.get(0))
            .optional()?;
        if existing.is_none() {
            transaction.execute("INSERT INTO work(oid, status) VALUES (?1, 0)", [oid])?;
            for (position, parent) in parents.iter().enumerate() {
                transaction.execute(
                    "INSERT INTO work_parent(oid, position, parent_oid) VALUES (?1, ?2, ?3)",
                    params![oid, position as i64, parent],
                )?;
            }
        } else {
            let actual = parents_for(&transaction, oid)?;
            if actual != parents {
                return Err(JournalError::Corrupt("parent list for duplicate work item"));
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Returns at most `limit` pending commits whose every parent has a completed
    /// or prepared mapping. Prepared parents allow one bounded write batch to
    /// advance through dependent commits without claiming they are durable yet.
    /// Ordering is stable insertion order, while parent order is retained separately.
    pub fn ready(&self, limit: usize) -> Result<Vec<PendingWork>, JournalError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT w.oid FROM work w WHERE w.status = 0 \
             AND NOT EXISTS (SELECT 1 FROM prepared_work prepared WHERE prepared.oid = w.oid) \
             AND NOT EXISTS (\
             SELECT 1 FROM work_parent p LEFT JOIN work pw ON pw.oid = p.parent_oid \
             LEFT JOIN prepared_work prepared ON prepared.oid = p.parent_oid \
             WHERE p.oid = w.oid AND (pw.oid IS NULL OR (pw.status != 1 AND prepared.oid IS NULL))) \
             ORDER BY w.sequence LIMIT ?1",
        )?;
        let oids = statement
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| row.get(0))?
            .collect::<Result<Vec<Vec<u8>>, _>>()?;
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
    pub fn missing_parents(&self, limit: usize) -> Result<Vec<Vec<u8>>, JournalError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut statement = self
            .connection
            .prepare(include_str!("journal/missing_parents.sql"))?;
        Ok(statement
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Number of completed and pending work rows, respectively.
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

fn parents_for(connection: &Connection, oid: &[u8]) -> Result<Vec<Vec<u8>>, rusqlite::Error> {
    let mut statement = connection
        .prepare("SELECT parent_oid FROM work_parent WHERE oid = ?1 ORDER BY position")?;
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
