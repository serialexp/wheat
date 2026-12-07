use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::{Connection, params};
use tempfile::NamedTempFile;
use thiserror::Error;
use wheat_core::{
    ApplicationMapId, ChangeId, ChangeObjectId, ConflictId, ConflictSetId, ContentId, ContentSetId,
    DirectoryChunkId, ObjectId, RetainedSetId, RevisionMapId, TreeId, ViewId,
};

/// What proving a wide directory's chunk found: see `verified_chunk_auth`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ChunkProof {
    /// The key bytes above the chunk where it was proved.
    pub key_above: Vec<u8>,
    /// The entries in the chunk and the chunks below it.
    pub entries: u64,
    /// The greatest height of a subdirectory among those entries, plus one; zero
    /// when they are all files.
    pub height: usize,
}

/// What is wrong with a lineage edge; see [`VerificationScratch::first_bad_lineage_edge`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BadLineageEdge {
    /// Its child is not a retained view.
    Unretained,
    /// Its child does not weigh more than its parent.
    NotIncreasing,
}

#[derive(Clone, Copy)]
pub(crate) enum RadixReceiptKind {
    // VisibleContent was used by the radix-trie content set walker. With flat sorted
    // blobs, visible_set() resolves the blob directly. Kept for schema stability.
    #[allow(dead_code)]
    VisibleContent = 1,
    RevisionMap = 2,
}

const SCHEMA: &str = include_str!("verification_sql/schema.sql");
const INSERT_CHANGE: &str = include_str!("verification_sql/insert_change.sql");
const CONTAINS_CHANGE: &str = include_str!("verification_sql/contains_change.sql");
const INSERT_CONTENT: &str = include_str!("verification_sql/insert_content.sql");
const CONTAINS_CONTENT: &str = include_str!("verification_sql/contains_content.sql");
const INSERT_RETAINED: &str = include_str!("verification_sql/insert_retained.sql");
const CONTAINS_RETAINED: &str = include_str!("verification_sql/contains_retained.sql");
const INSERT_TREE_AUTH: &str = include_str!("verification_sql/insert_tree_auth.sql");
const CONTAINS_TREE_AUTH: &str = include_str!("verification_sql/contains_tree_auth.sql");
const INSERT_TREE_SEMANTICS: &str = include_str!("verification_sql/insert_tree_semantics.sql");
const CONTAINS_TREE_SEMANTICS: &str = include_str!("verification_sql/contains_tree_semantics.sql");
const INSERT_CHUNK_AUTH: &str = include_str!("verification_sql/insert_chunk_auth.sql");
const CONTAINS_CHUNK_AUTH: &str = include_str!("verification_sql/contains_chunk_auth.sql");
const INSERT_CHUNK_SEMANTICS: &str = include_str!("verification_sql/insert_chunk_semantics.sql");
const CONTAINS_CHUNK_SEMANTICS: &str =
    include_str!("verification_sql/contains_chunk_semantics.sql");
const INSERT_RADIX_NODE: &str = include_str!("verification_sql/insert_radix_node.sql");
const CONTAINS_RADIX_NODE: &str = include_str!("verification_sql/contains_radix_node.sql");
const INSERT_MAP_PAIR: &str = include_str!("verification_sql/insert_map_pair.sql");
const CONTAINS_MAP_PAIR: &str = include_str!("verification_sql/contains_map_pair.sql");
const INSERT_PRODUCED_CONFLICT: &str =
    include_str!("verification_sql/insert_produced_conflict.sql");
const CONTAINS_PRODUCED_CONFLICT: &str =
    include_str!("verification_sql/contains_produced_conflict.sql");
const DELETE_PRODUCED_CONFLICTS: &str =
    include_str!("verification_sql/delete_produced_conflicts.sql");
const INSERT_TREE_CONTENT_COUNT: &str =
    include_str!("verification_sql/insert_tree_content_count.sql");
const CONTENT_COUNT: &str = include_str!("verification_sql/content_count.sql");
const UPDATE_TREE_CONTENT_COUNT: &str =
    include_str!("verification_sql/update_tree_content_count.sql");
const DELETE_TREE_CONTENT_COUNT: &str =
    include_str!("verification_sql/delete_tree_content_count.sql");
const COUNT_TREE_CONTENTS: &str = include_str!("verification_sql/count_tree_contents.sql");
const INSERT_LINEAGE_EDGE: &str = include_str!("verification_sql/insert_lineage_edge.sql");
const HAS_LINEAGE_PARENT: &str = include_str!("verification_sql/has_lineage_parent.sql");
const HAS_LINEAGE_EDGE: &str = include_str!("verification_sql/has_lineage_edge.sql");
const LINEAGE_CHILDREN: &str = include_str!("verification_sql/lineage_children.sql");
const INSERT_VIEW_WEIGHT: &str = include_str!("verification_sql/insert_view_weight.sql");
const FIRST_BAD_LINEAGE_EDGE: &str = include_str!("verification_sql/first_bad_lineage_edge.sql");
const VIEWS_BY_WEIGHT: &str = include_str!("verification_sql/views_by_weight.sql");
const REACHED_LINEAGE_PARENT: &str = include_str!("verification_sql/reached_lineage_parent.sql");
const INSERT_LINEAGE_REACHED: &str = include_str!("verification_sql/insert_lineage_reached.sql");

#[derive(Debug, Error)]
pub enum VerificationScratchError {
    #[error("verification scratch file failed")]
    File(#[from] std::io::Error),
    #[error("verification scratch database failed")]
    Database(#[from] rusqlite::Error),
    #[error("tree content count underflow for {content}")]
    TreeContentCountUnderflow { content: ContentId },
    #[error("tree content count overflow for {content}")]
    TreeContentCountOverflow { content: ContentId },
}

/// A fresh, bounded-cache, automatically deleted index for one verification run.
///
/// The connection sits behind a mutex so a validation future holding `&self` across
/// an await is `Send`, as the server's tasks need. One run uses it from one task, so
/// the lock is never contended.
pub(crate) struct VerificationScratch {
    connection: Mutex<Connection>,
    _file: NamedTempFile,
}

impl VerificationScratch {
    pub(crate) fn new() -> Result<Self, VerificationScratchError> {
        let file = NamedTempFile::new()?;
        let connection = Connection::open(file.path())?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self {
            connection: Mutex::new(connection),
            _file: file,
        })
    }

    /// The connection. A panic mid-statement leaves nothing half-done that a later
    /// statement could misread, so a poisoned lock is taken as is.
    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn insert_change(
        &self,
        logical: ChangeId,
        object: ChangeObjectId,
    ) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(INSERT_CHANGE)?
            .execute(params![
                logical.as_bytes().as_slice(),
                object.as_bytes().as_slice()
            ])?
            == 1)
    }

    pub(crate) fn contains_change(&self, id: ChangeId) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(CONTAINS_CHANGE)?
            .query_row([id.as_bytes().as_slice()], |row| row.get(0))?)
    }

    pub(crate) fn insert_content(&self, id: ContentId) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_CONTENT)?
            .execute([id.as_bytes().as_slice()])?;
        Ok(())
    }

    pub(crate) fn contains_content(&self, id: ContentId) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(CONTAINS_CONTENT)?
            .query_row([id.as_bytes().as_slice()], |row| row.get(0))?)
    }

    pub(crate) fn insert_retained(
        &self,
        family: u8,
        id: ObjectId,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_RETAINED)?
            .execute(params![family, id.as_bytes().as_slice()])?;
        Ok(())
    }

    pub(crate) fn contains_retained(
        &self,
        family: u8,
        id: ObjectId,
    ) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(CONTAINS_RETAINED)?
            .query_row(params![family, id.as_bytes().as_slice()], |row| row.get(0))?)
    }

    pub(crate) fn tree_height(
        &self,
        tree: TreeId,
    ) -> Result<Option<usize>, VerificationScratchError> {
        match self
            .connection()
            .prepare_cached(CONTAINS_TREE_AUTH)?
            .query_row([tree.as_bytes().as_slice()], |row| row.get(0))
        {
            Ok(height) => Ok(Some(height)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn record_tree_height(
        &self,
        tree: TreeId,
        height: usize,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_TREE_AUTH)?
            .execute(params![tree.as_bytes().as_slice(), height])?;
        Ok(())
    }

    pub(crate) fn tree_semantics_verified(
        &self,
        tree: TreeId,
        aggregate: ContentSetId,
    ) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(CONTAINS_TREE_SEMANTICS)?
            .query_row(
                params![tree.as_bytes().as_slice(), aggregate.as_bytes().as_slice()],
                |row| row.get(0),
            )?)
    }

    pub(crate) fn record_tree_semantics(
        &self,
        tree: TreeId,
        aggregate: ContentSetId,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_TREE_SEMANTICS)?
            .execute(params![
                tree.as_bytes().as_slice(),
                aggregate.as_bytes().as_slice()
            ])?;
        Ok(())
    }

    pub(crate) fn chunk_proof(
        &self,
        chunk: DirectoryChunkId,
    ) -> Result<Option<ChunkProof>, VerificationScratchError> {
        match self
            .connection()
            .prepare_cached(CONTAINS_CHUNK_AUTH)?
            .query_row([chunk.as_bytes().as_slice()], |row| {
                Ok(ChunkProof {
                    key_above: row.get(0)?,
                    entries: row.get(1)?,
                    height: row.get(2)?,
                })
            }) {
            Ok(proof) => Ok(Some(proof)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn record_chunk_proof(
        &self,
        chunk: DirectoryChunkId,
        proof: &ChunkProof,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_CHUNK_AUTH)?
            .execute(params![
                chunk.as_bytes().as_slice(),
                proof.key_above,
                proof.entries,
                proof.height
            ])?;
        Ok(())
    }

    pub(crate) fn chunk_semantics_verified(
        &self,
        chunk: DirectoryChunkId,
        aggregate: ContentSetId,
    ) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(CONTAINS_CHUNK_SEMANTICS)?
            .query_row(
                params![chunk.as_bytes().as_slice(), aggregate.as_bytes().as_slice()],
                |row| row.get(0),
            )?)
    }

    pub(crate) fn record_chunk_semantics(
        &self,
        chunk: DirectoryChunkId,
        aggregate: ContentSetId,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_CHUNK_SEMANTICS)?
            .execute(params![
                chunk.as_bytes().as_slice(),
                aggregate.as_bytes().as_slice()
            ])?;
        Ok(())
    }

    pub(crate) fn clear_tree_content_counts(&self) -> Result<(), VerificationScratchError> {
        self.connection()
            .execute("DELETE FROM tree_content_counts", [])?;
        Ok(())
    }

    /// The number of distinct contents with a positive count.
    pub(crate) fn tree_content_entries(&self) -> Result<u64, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(COUNT_TREE_CONTENTS)?
            .query_row([], |row| row.get(0))?)
    }

    pub(crate) fn adjust_tree_content_count(
        &self,
        content: ContentId,
        delta: i64,
    ) -> Result<(), VerificationScratchError> {
        let count = self.tree_content_count(content)? as i64;
        let next = count
            .checked_add(delta)
            .ok_or(VerificationScratchError::TreeContentCountOverflow { content })?;
        if next < 0 {
            return Err(VerificationScratchError::TreeContentCountUnderflow { content });
        }
        if next == 0 {
            self.connection()
                .prepare_cached(DELETE_TREE_CONTENT_COUNT)?
                .execute([content.as_bytes().as_slice()])?;
        } else if count == 0 {
            self.connection()
                .prepare_cached(INSERT_TREE_CONTENT_COUNT)?
                .execute(params![content.as_bytes().as_slice(), next])?;
        } else {
            self.connection()
                .prepare_cached(UPDATE_TREE_CONTENT_COUNT)?
                .execute(params![content.as_bytes().as_slice(), delta])?;
        }
        Ok(())
    }

    pub(crate) fn tree_content_count(
        &self,
        content: ContentId,
    ) -> Result<u64, VerificationScratchError> {
        match self
            .connection()
            .prepare_cached(CONTENT_COUNT)?
            .query_row([content.as_bytes().as_slice()], |row| row.get(0))
        {
            Ok(count) => Ok(count),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
            Err(error) => Err(error.into()),
        }
    }

    /// A contextual receipt is valid only for the exact prefix at which this
    /// canonical node was reached. A node ID alone is insufficient because the
    /// same path-compressed node can occur beneath multiple incoming edges.
    pub(crate) fn radix_node_verified(
        &self,
        kind: RadixReceiptKind,
        context: &[u8],
        node: ObjectId,
        prefix: &[u8],
    ) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(CONTAINS_RADIX_NODE)?
            .query_row(
                params![kind as u8, context, node.as_bytes().as_slice(), prefix],
                |row| row.get(0),
            )?)
    }

    pub(crate) fn record_radix_node(
        &self,
        kind: RadixReceiptKind,
        context: &[u8],
        node: ObjectId,
        prefix: &[u8],
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_RADIX_NODE)?
            .execute(params![
                kind as u8,
                context,
                node.as_bytes().as_slice(),
                prefix
            ])?;
        Ok(())
    }

    pub(crate) fn map_pair_verified(
        &self,
        application: ApplicationMapId,
        revision: RevisionMapId,
        prefix: &[u8],
        application_skip: usize,
        revision_skip: usize,
        retained: RetainedSetId,
        conflicts: ConflictSetId,
    ) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(CONTAINS_MAP_PAIR)?
            .query_row(
                params![
                    application.as_bytes().as_slice(),
                    revision.as_bytes().as_slice(),
                    prefix,
                    application_skip,
                    revision_skip,
                    retained.as_bytes().as_slice(),
                    conflicts.as_bytes().as_slice()
                ],
                |row| row.get(0),
            )?)
    }

    pub(crate) fn record_map_pair(
        &self,
        application: ApplicationMapId,
        revision: RevisionMapId,
        prefix: &[u8],
        application_skip: usize,
        revision_skip: usize,
        retained: RetainedSetId,
        conflicts: ConflictSetId,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_MAP_PAIR)?
            .execute(params![
                application.as_bytes().as_slice(),
                revision.as_bytes().as_slice(),
                prefix,
                application_skip,
                revision_skip,
                retained.as_bytes().as_slice(),
                conflicts.as_bytes().as_slice()
            ])?;
        Ok(())
    }

    /// Start collecting conflict-production evidence for one view. Evidence must
    /// never flow between views that happen to share the same conflict-set root.
    pub(crate) fn clear_produced_conflicts(&self) -> Result<(), VerificationScratchError> {
        self.connection().execute(DELETE_PRODUCED_CONFLICTS, [])?;
        Ok(())
    }

    pub(crate) fn insert_produced_conflict(
        &self,
        root: ConflictSetId,
        conflict: ConflictId,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_PRODUCED_CONFLICT)?
            .execute(params![
                root.as_bytes().as_slice(),
                conflict.as_bytes().as_slice()
            ])?;
        Ok(())
    }

    pub(crate) fn contains_produced_conflict(
        &self,
        root: ConflictSetId,
        conflict: ConflictId,
    ) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(CONTAINS_PRODUCED_CONFLICT)?
            .query_row(
                params![root.as_bytes().as_slice(), conflict.as_bytes().as_slice()],
                |row| row.get(0),
            )?)
    }
}

impl VerificationScratch {
    /// Records the lineage edge `parent` → `child`. A repeated edge fails: lineage
    /// children are a set.
    pub(crate) fn insert_lineage_edge(
        &self,
        parent: ViewId,
        child: ViewId,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_LINEAGE_EDGE)?
            .execute(params![
                parent.as_bytes().as_slice(),
                child.as_bytes().as_slice()
            ])?;
        Ok(())
    }

    /// Whether some lineage edge leads to `child`.
    pub(crate) fn has_lineage_parent(
        &self,
        child: ViewId,
    ) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(HAS_LINEAGE_PARENT)?
            .query_row([child.as_bytes().as_slice()], |row| row.get(0))?)
    }

    pub(crate) fn has_lineage_edge(
        &self,
        parent: ViewId,
        child: ViewId,
    ) -> Result<bool, VerificationScratchError> {
        Ok(self
            .connection()
            .prepare_cached(HAS_LINEAGE_EDGE)?
            .query_row(
                params![parent.as_bytes().as_slice(), child.as_bytes().as_slice()],
                |row| row.get(0),
            )?)
    }

    /// The lineage children of `parent`, in ID order, into `children` (cleared first).
    pub(crate) fn lineage_children(
        &self,
        parent: ViewId,
        children: &mut Vec<ViewId>,
    ) -> Result<(), VerificationScratchError> {
        children.clear();
        let connection = self.connection();
        let mut statement = connection.prepare_cached(LINEAGE_CHILDREN)?;
        let mut rows = statement.query([parent.as_bytes().as_slice()])?;
        while let Some(row) = rows.next()? {
            children.push(ViewId::from_digest(row.get(0)?));
        }
        Ok(())
    }

    /// Records retained view `view`'s weight. Each view has one.
    pub(crate) fn insert_view_weight(
        &self,
        view: ViewId,
        weight: u64,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_VIEW_WEIGHT)?
            .execute(params![weight_key(weight), view.as_bytes().as_slice()])?;
        Ok(())
    }

    /// The first lineage edge, in (parent, child) order, that names an unretained
    /// child or does not increase the weight; the parents are retained views, whose
    /// weights are all recorded.
    pub(crate) fn first_bad_lineage_edge(
        &self,
    ) -> Result<Option<BadLineageEdge>, VerificationScratchError> {
        match self
            .connection()
            .prepare_cached(FIRST_BAD_LINEAGE_EDGE)?
            .query_row([], |row| row.get::<_, bool>(0))
        {
            Ok(true) => Ok(Some(BadLineageEdge::Unretained)),
            Ok(false) => Ok(Some(BadLineageEdge::NotIncreasing)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// At most `limit` retained views in (weight, ID) order after `after`, into
    /// `views` (cleared first).
    pub(crate) fn views_by_weight(
        &self,
        after: Option<(u64, ViewId)>,
        limit: usize,
        views: &mut Vec<(u64, ViewId)>,
    ) -> Result<(), VerificationScratchError> {
        views.clear();
        let weight = after.map(|(weight, _)| weight_key(weight));
        let view = after.map(|(_, view)| *view.as_bytes());
        let connection = self.connection();
        let mut statement = connection.prepare_cached(VIEWS_BY_WEIGHT)?;
        let mut rows = statement.query(params![
            weight,
            view.as_ref().map(<[u8; 32]>::as_slice),
            i64::try_from(limit).unwrap_or(i64::MAX)
        ])?;
        while let Some(row) = rows.next()? {
            views.push((
                weight_from_key(row.get(0)?),
                ViewId::from_digest(row.get(1)?),
            ));
        }
        Ok(())
    }

    /// The first, by ID, of `child`'s lineage parents already reached.
    pub(crate) fn reached_lineage_parent(
        &self,
        child: ViewId,
    ) -> Result<Option<ViewId>, VerificationScratchError> {
        match self
            .connection()
            .prepare_cached(REACHED_LINEAGE_PARENT)?
            .query_row([child.as_bytes().as_slice()], |row| {
                row.get::<_, [u8; 32]>(0)
            }) {
            Ok(parent) => Ok(Some(ViewId::from_digest(parent))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn record_lineage_reached(
        &self,
        view: ViewId,
    ) -> Result<(), VerificationScratchError> {
        self.connection()
            .prepare_cached(INSERT_LINEAGE_REACHED)?
            .execute([view.as_bytes().as_slice()])?;
        Ok(())
    }
}

/// A view weight as SQLite stores it: a weight is a `u64` and SQLite's integers are
/// signed, so the top bit is flipped, which maps `0..=u64::MAX` onto
/// `i64::MIN..=i64::MAX` in the same order.
fn weight_key(weight: u64) -> i64 {
    weight.cast_signed() ^ i64::MIN
}

/// The weight [`weight_key`] stored as `key`.
fn weight_from_key(key: i64) -> u64 {
    (key ^ i64::MIN).cast_unsigned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_page_in_weight_order_across_the_whole_range() {
        let scratch = VerificationScratch::new().unwrap();
        let weights = [u64::MAX, 1 << 63, (1 << 63) - 1, 1, 0];
        for (index, weight) in (0u8..).zip(weights) {
            scratch
                .insert_view_weight(ViewId::from_digest([index; 32]), weight)
                .unwrap();
        }
        // A second view at the top weight, ordered after it by ID.
        scratch
            .insert_view_weight(ViewId::from_digest([9; 32]), u64::MAX)
            .unwrap();
        let mut seen = Vec::new();
        let mut page = Vec::new();
        let mut after = None;
        loop {
            scratch.views_by_weight(after, 2, &mut page).unwrap();
            let Some(&last) = page.last() else { break };
            seen.extend(
                page.iter()
                    .map(|&(weight, view)| (weight, view.as_bytes()[0])),
            );
            after = Some(last);
        }
        assert_eq!(
            seen,
            [
                (0, 4),
                (1, 3),
                ((1 << 63) - 1, 2),
                (1 << 63, 1),
                (u64::MAX, 0),
                (u64::MAX, 9),
            ]
        );
    }

    #[test]
    fn tree_content_entries_count_only_positive_counts() {
        let scratch = VerificationScratch::new().unwrap();
        let one = ContentId::from_digest([7; 32]);
        let two = ContentId::from_digest([8; 32]);
        scratch.adjust_tree_content_count(one, 2).unwrap();
        scratch.adjust_tree_content_count(two, 1).unwrap();
        assert_eq!(scratch.tree_content_entries().unwrap(), 2);
        scratch.adjust_tree_content_count(two, -1).unwrap();
        assert_eq!(scratch.tree_content_count(two).unwrap(), 0);
        assert_eq!(scratch.tree_content_count(one).unwrap(), 2);
        assert_eq!(scratch.tree_content_entries().unwrap(), 1);
        scratch.clear_tree_content_counts().unwrap();
        assert_eq!(scratch.tree_content_entries().unwrap(), 0);
    }
}
