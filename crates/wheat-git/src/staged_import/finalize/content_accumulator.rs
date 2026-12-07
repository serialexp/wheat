use std::{future::Future, pin::Pin};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use thiserror::Error;
use wheat_core::{
    ChangeId, ChangeMapChild, ChangeMapId, ChangeMapNode, ChangeObjectId, ContentId, ContentMapId,
    ContentSetChild, ContentSetId, ContentSetNode, ObjectId, RetainedSetChild, RetainedSetId,
    RetainedSetNode, ViewId, ViewLineageMapChild, ViewLineageMapId, ViewLineageMapNode,
};
use wheat_store::{
    CollectionError, ContentMapError, ContentMapStore, ContentSetStore, ImmutableObjectStore,
    ObjectStoreError, RetainedSetStore,
};

type BuildFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ContentAccumulatorError>> + 'a>>;

/// How many parents the view lineage builds child sets for between two writes of
/// the accumulator.
const LINEAGE_PAGE: usize = 256;

#[derive(Debug, Error)]
pub enum ContentAccumulatorError {
    #[error("finalization accumulator database failed")]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Collection(#[from] CollectionError),
    #[error(transparent)]
    ContentMap(#[from] ContentMapError),
    #[error(transparent)]
    Object(#[from] ObjectStoreError),
    #[error("content-set value occurs before terminal depth")]
    NonterminalValue,
    #[error("an accumulated map key has no value")]
    MissingValue,
}

/// A disk-backed inventory used while finalization authenticates mappings: the
/// unique sets of the repository state, and the change map and view lineage, which
/// grow with history as well.
///
/// SQLite's empty path creates a private temporary on-disk database which is removed when the
/// connection closes. Only radix traversal state (at most one node per key byte) and output
/// chunks are held in memory, so finalization's memory does not grow with the history.
pub(crate) struct ContentAccumulator {
    connection: Connection,
}

impl ContentAccumulator {
    pub(crate) fn new() -> Result<Self, ContentAccumulatorError> {
        let connection = Connection::open("")?;
        connection.execute_batch(
            "PRAGMA temp_store = FILE;
             PRAGMA cache_size = -8192;
             CREATE TABLE content_ids (id BLOB PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE retained_changes (id BLOB PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE retained_views (id BLOB PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE retained_revisions (id BLOB PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE retained_applications (id BLOB PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE change_objects (id BLOB PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE view_edges (
                 parent BLOB NOT NULL,
                 id BLOB NOT NULL,
                 PRIMARY KEY (parent, id)
             ) WITHOUT ROWID;
             CREATE TABLE view_lineage (id BLOB PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;",
        )?;
        Ok(Self { connection })
    }

    pub(crate) fn begin_page(&mut self) -> Result<Transaction<'_>, ContentAccumulatorError> {
        Ok(self.connection.transaction()?)
    }

    pub(crate) fn insert_retained(
        transaction: &Transaction<'_>,
        table: RetainedTable,
        id: ObjectId,
    ) -> Result<(), ContentAccumulatorError> {
        transaction
            .prepare_cached(table.insert_sql())?
            .execute(params![id.as_bytes().as_slice()])?;
        Ok(())
    }

    pub(crate) fn insert_content(
        transaction: &Transaction<'_>,
        id: ContentId,
    ) -> Result<(), ContentAccumulatorError> {
        transaction
            .prepare_cached("INSERT OR IGNORE INTO content_ids (id) VALUES (?1)")?
            .execute(params![id.as_bytes().as_slice()])?;
        Ok(())
    }

    /// Records the stored change object of one change. Each imported commit has its
    /// own change, so a change recorded twice is refused rather than overwritten.
    pub(crate) fn insert_change_object(
        transaction: &Transaction<'_>,
        change: ChangeId,
        object: ChangeObjectId,
    ) -> Result<(), ContentAccumulatorError> {
        transaction
            .prepare_cached("INSERT INTO change_objects (id, value) VALUES (?1, ?2)")?
            .execute(params![
                change.as_bytes().as_slice(),
                object.as_bytes().as_slice()
            ])?;
        Ok(())
    }

    /// Records that `child` was composed onto `parent`. An edge recorded twice is kept once.
    pub(crate) fn insert_view_edge(
        transaction: &Transaction<'_>,
        parent: ViewId,
        child: ViewId,
    ) -> Result<(), ContentAccumulatorError> {
        transaction
            .prepare_cached("INSERT OR IGNORE INTO view_edges (parent, id) VALUES (?1, ?2)")?
            .execute(params![
                parent.as_bytes().as_slice(),
                child.as_bytes().as_slice()
            ])?;
        Ok(())
    }

    /// Records the blobs a view's content map names that its composition parent's does
    /// not. Every view's parent is retained too, so starting from the empty base view
    /// this covers every blob any view names, while each view costs only what its
    /// commit changed rather than a read of its whole map.
    pub(crate) async fn insert_view_content<S: ImmutableObjectStore>(
        transaction: &Transaction<'_>,
        maps: &ContentMapStore<'_, S>,
        parent: ContentMapId,
        view: ContentMapId,
    ) -> Result<(), ContentAccumulatorError> {
        for content in maps.added(parent, view).await? {
            Self::insert_content(transaction, content)?;
        }
        Ok(())
    }

    pub(crate) async fn build_content<S: ImmutableObjectStore>(
        &self,
        store: &ContentSetStore<'_, S>,
    ) -> Result<ContentSetId, ContentAccumulatorError> {
        self.build(store, Table::Content, None).await
    }

    pub(crate) async fn build_retained<S: ImmutableObjectStore>(
        &self,
        store: &RetainedSetStore<'_, S>,
        table: RetainedTable,
    ) -> Result<RetainedSetId, ContentAccumulatorError> {
        self.build(store, Table::Retained(table), None).await
    }

    /// Builds the canonical change map of every recorded change object, the map
    /// [`wheat_core::build_change_map`] builds from the same entries.
    pub(crate) async fn build_change_map<S: ImmutableObjectStore>(
        &self,
        objects: &S,
    ) -> Result<ChangeMapId, ContentAccumulatorError> {
        self.build(&ChangeMapWriter(objects), Table::ChangeObjects, None)
            .await
    }

    /// Builds the canonical view lineage of every recorded edge, the map
    /// [`wheat_core::build_view_lineage_map`] builds from the same edges: each parent's
    /// children become a retained set, and the parents a map to those sets. Parents are
    /// taken a page at a time, so neither the edges nor the sets are held in memory.
    pub(crate) async fn build_view_lineage<S: ImmutableObjectStore>(
        &mut self,
        objects: &S,
    ) -> Result<ViewLineageMapId, ContentAccumulatorError> {
        let children = RetainedSetStore::new(objects);
        let mut after = Vec::new();
        loop {
            let parents = {
                let mut statement = self.connection.prepare_cached(
                    "SELECT DISTINCT parent FROM view_edges WHERE parent > ?1 \
                     ORDER BY parent LIMIT ?2",
                )?;
                statement
                    .query_map(params![after, LINEAGE_PAGE as i64], |row| {
                        row.get::<_, Vec<u8>>(0)
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            let Some(last) = parents.last() else {
                break;
            };
            after.clone_from(last);
            let mut sets = Vec::with_capacity(parents.len());
            for parent in parents {
                let set = self
                    .build(&children, Table::ViewEdges, Some(&parent))
                    .await?;
                sets.push((parent, set));
            }
            let transaction = self.connection.transaction()?;
            {
                let mut insert = transaction
                    .prepare_cached("INSERT INTO view_lineage (id, value) VALUES (?1, ?2)")?;
                for (parent, set) in &sets {
                    insert.execute(params![parent, set.as_bytes().as_slice()])?;
                }
            }
            transaction.commit()?;
        }
        self.build(&ViewLineageWriter(objects), Table::ViewLineage, None)
            .await
    }

    async fn build<St: SortedRadix>(
        &self,
        store: &St,
        table: Table,
        scope: Option<&[u8]>,
    ) -> Result<St::Id, ContentAccumulatorError> {
        let Some((first, first_value, last)) = self.bounds(table, scope)? else {
            return store.write(Vec::new(), None, Vec::new(), Vec::new()).await;
        };
        self.build_range(store, table, scope, first, first_value, last, 0)
            .await
    }

    /// Builds the subtree of the keys from `first` to `last`, which share their first
    /// `depth` bytes; `first_value` is the value of `first`, needed only when it is the
    /// sole key.
    #[allow(clippy::too_many_arguments)]
    fn build_range<'a, St: SortedRadix>(
        &'a self,
        store: &'a St,
        table: Table,
        scope: Option<&'a [u8]>,
        first: Vec<u8>,
        first_value: Option<Vec<u8>>,
        last: Vec<u8>,
        depth: usize,
    ) -> BuildFuture<'a, St::Id> {
        Box::pin(async move {
            if first == last {
                let value = St::decode_value(first_value)?;
                store
                    .write(first[depth..].to_vec(), Some(value), vec![], vec![])
                    .await
            } else {
                let common = common_prefix(&first[depth..], &last[depth..]);
                let end = depth + common;
                let mut children = Vec::new();
                let mut inline_entries = Vec::new();
                for (edge, child_first, child_value, child_last) in
                    self.groups(table, scope, &first, &last, end)?
                {
                    if child_first == child_last {
                        // Single-entry group: inline instead of creating a child.
                        inline_entries
                            .push((child_first[end..].to_vec(), St::decode_value(child_value)?));
                    } else {
                        let child = self
                            .build_range(
                                store,
                                table,
                                scope,
                                child_first,
                                None,
                                child_last,
                                end + 1,
                            )
                            .await?;
                        children.push((edge, child));
                    }
                }
                store
                    .write(first[depth..end].to_vec(), None, children, inline_entries)
                    .await
            }
        })
    }

    /// The first key with its value, and the last key, of a table, or of one parent's
    /// rows of it.
    #[allow(clippy::type_complexity)]
    fn bounds(
        &self,
        table: Table,
        scope: Option<&[u8]>,
    ) -> Result<Option<(Vec<u8>, Option<Vec<u8>>, Vec<u8>)>, ContentAccumulatorError> {
        // A scoped build reads one parent's rows of the view edges.
        let filter = if scope.is_some() {
            "WHERE parent = ?1"
        } else {
            ""
        };
        let first = format!(
            "SELECT id, {} FROM {} {filter} ORDER BY id LIMIT 1",
            table.value_column(),
            table.name()
        );
        let last = format!(
            "SELECT id FROM {} {filter} ORDER BY id DESC LIMIT 1",
            table.name()
        );
        let scope_params = scope.into_iter().collect::<Vec<_>>();
        let first = self
            .connection
            .prepare_cached(&first)?
            .query_row(rusqlite::params_from_iter(&scope_params), |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
            })
            .optional()?;
        let last = self
            .connection
            .prepare_cached(&last)?
            .query_row(rusqlite::params_from_iter(&scope_params), |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .optional()?;
        match (first, last) {
            (Some((first, value)), Some(last)) => Ok(Some((first, value, last))),
            (None, None) => Ok(None),
            _ => unreachable!("both bounds come from the same rows"),
        }
    }

    /// The keys from `first` to `last` grouped by their byte at `byte`: each group's
    /// edge, first key, that key's value when it is the group's only key, and last key.
    #[allow(clippy::type_complexity)]
    fn groups(
        &self,
        table: Table,
        scope: Option<&[u8]>,
        first: &[u8],
        last: &[u8],
        byte: usize,
    ) -> Result<Vec<(u8, Vec<u8>, Option<Vec<u8>>, Vec<u8>)>, ContentAccumulatorError> {
        let sql = format!(
            "SELECT substr(id, ?1, 1), MIN(id), MIN({}), MAX(id) FROM {} \
             WHERE id >= ?2 AND id <= ?3 {} GROUP BY substr(id, ?1, 1) ORDER BY 1",
            table.value_column(),
            table.name(),
            if scope.is_some() {
                "AND parent = ?4"
            } else {
                ""
            }
        );
        let mut statement = self.connection.prepare_cached(&sql)?;
        let byte = byte as i64 + 1;
        let mut parameters: Vec<&dyn rusqlite::ToSql> = vec![&byte, &first, &last];
        if let Some(scope) = &scope {
            parameters.push(scope);
        }
        let rows = statement.query_map(parameters.as_slice(), |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (edge, first, value, last) = row?;
            if edge.len() != 1 {
                return Err(ContentAccumulatorError::NonterminalValue);
            }
            Ok((edge[0], first, value, last))
        })
        .collect()
    }
}

/// A canonical radix collection the accumulator builds from one sorted table: a set,
/// whose value is `()`, or a map to a 32-byte ID.
trait SortedRadix {
    type Id: Copy;
    type Value;
    /// The value stored beside a key; sets store none.
    fn decode_value(bytes: Option<Vec<u8>>) -> Result<Self::Value, ContentAccumulatorError>;
    /// Writes one canonical node, as the sorted builder lays it out.
    async fn write(
        &self,
        prefix: Vec<u8>,
        terminal: Option<Self::Value>,
        children: Vec<(u8, Self::Id)>,
        entries: Vec<(Vec<u8>, Self::Value)>,
    ) -> Result<Self::Id, ContentAccumulatorError>;
}

impl<S: ImmutableObjectStore> SortedRadix for RetainedSetStore<'_, S> {
    type Id = RetainedSetId;
    type Value = ();
    fn decode_value(_: Option<Vec<u8>>) -> Result<(), ContentAccumulatorError> {
        Ok(())
    }
    async fn write(
        &self,
        prefix: Vec<u8>,
        terminal: Option<()>,
        children: Vec<(u8, RetainedSetId)>,
        entries: Vec<(Vec<u8>, ())>,
    ) -> Result<RetainedSetId, ContentAccumulatorError> {
        let children = children
            .into_iter()
            .map(|(edge, child)| RetainedSetChild { edge, child })
            .collect();
        let entries = entries.into_iter().map(|(suffix, ())| suffix).collect();
        let node = RetainedSetNode::new(prefix, terminal.is_some(), children, entries)
            .expect("sorted builder emits a canonical retained node");
        Ok(self.write_node(node).await?)
    }
}

impl<S: ImmutableObjectStore> SortedRadix for ContentSetStore<'_, S> {
    type Id = ContentSetId;
    type Value = ();
    fn decode_value(_: Option<Vec<u8>>) -> Result<(), ContentAccumulatorError> {
        Ok(())
    }
    async fn write(
        &self,
        prefix: Vec<u8>,
        terminal: Option<()>,
        children: Vec<(u8, ContentSetId)>,
        entries: Vec<(Vec<u8>, ())>,
    ) -> Result<ContentSetId, ContentAccumulatorError> {
        let children = children
            .into_iter()
            .map(|(edge, child)| ContentSetChild { edge, child })
            .collect();
        let entries = entries.into_iter().map(|(suffix, ())| suffix).collect();
        let node = ContentSetNode::new(prefix, terminal.is_some(), children, entries)
            .expect("sorted builder emits a canonical content-set node");
        Ok(self.write_node(node).await?)
    }
}

/// Writes change-map nodes, which map a change to its stored change object.
struct ChangeMapWriter<'a, S>(&'a S);

impl<S: ImmutableObjectStore> SortedRadix for ChangeMapWriter<'_, S> {
    type Id = ChangeMapId;
    type Value = ChangeObjectId;
    fn decode_value(bytes: Option<Vec<u8>>) -> Result<ChangeObjectId, ContentAccumulatorError> {
        Ok(ChangeObjectId::from_digest(decode_value(bytes)?))
    }
    async fn write(
        &self,
        prefix: Vec<u8>,
        terminal: Option<ChangeObjectId>,
        children: Vec<(u8, ChangeMapId)>,
        entries: Vec<(Vec<u8>, ChangeObjectId)>,
    ) -> Result<ChangeMapId, ContentAccumulatorError> {
        let children = children
            .into_iter()
            .map(|(edge, child)| ChangeMapChild { edge, child })
            .collect();
        let node = ChangeMapNode::new(prefix, terminal, children, entries)
            .expect("sorted builder emits a canonical change-map node");
        let id = node.id();
        self.0
            .put_if_absent(id.into(), &node.canonical_bytes())
            .await?;
        Ok(id)
    }
}

/// Writes view-lineage nodes, which map a parent view to the retained set of its children.
struct ViewLineageWriter<'a, S>(&'a S);

impl<S: ImmutableObjectStore> SortedRadix for ViewLineageWriter<'_, S> {
    type Id = ViewLineageMapId;
    type Value = RetainedSetId;
    fn decode_value(bytes: Option<Vec<u8>>) -> Result<RetainedSetId, ContentAccumulatorError> {
        Ok(RetainedSetId::from_digest(decode_value(bytes)?))
    }
    async fn write(
        &self,
        prefix: Vec<u8>,
        terminal: Option<RetainedSetId>,
        children: Vec<(u8, ViewLineageMapId)>,
        entries: Vec<(Vec<u8>, RetainedSetId)>,
    ) -> Result<ViewLineageMapId, ContentAccumulatorError> {
        let children = children
            .into_iter()
            .map(|(edge, child)| ViewLineageMapChild { edge, child })
            .collect();
        let node = ViewLineageMapNode::new(prefix, terminal, children, entries)
            .expect("sorted builder emits a canonical view-lineage node");
        let id = node.id();
        self.0
            .put_if_absent(id.into(), &node.canonical_bytes())
            .await?;
        Ok(id)
    }
}

fn decode_value(bytes: Option<Vec<u8>>) -> Result<[u8; 32], ContentAccumulatorError> {
    let bytes = bytes.ok_or(ContentAccumulatorError::MissingValue)?;
    Ok(bytes.try_into().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            32,
            rusqlite::types::Type::Blob,
            "invalid digest length".into(),
        )
    })?)
}

fn common_prefix(left: &[u8], right: &[u8]) -> usize {
    left.iter()
        .zip(right)
        .take_while(|(left, right)| left == right)
        .count()
}

#[derive(Clone, Copy)]
pub(crate) enum RetainedTable {
    Changes,
    Views,
    Revisions,
    Applications,
}

impl RetainedTable {
    fn insert_sql(self) -> &'static str {
        match self {
            Self::Changes => "INSERT OR IGNORE INTO retained_changes (id) VALUES (?1)",
            Self::Views => "INSERT OR IGNORE INTO retained_views (id) VALUES (?1)",
            Self::Revisions => "INSERT OR IGNORE INTO retained_revisions (id) VALUES (?1)",
            Self::Applications => "INSERT OR IGNORE INTO retained_applications (id) VALUES (?1)",
        }
    }
}

/// The accumulator's sorted, unique key tables. Each keys its rows by `id`; the map
/// tables keep a `value` beside it, and the view edges a `parent` that scopes a build
/// to one parent's children.
#[derive(Clone, Copy)]
enum Table {
    Retained(RetainedTable),
    Content,
    ChangeObjects,
    ViewEdges,
    ViewLineage,
}

impl Table {
    fn name(self) -> &'static str {
        match self {
            Self::Retained(RetainedTable::Changes) => "retained_changes",
            Self::Retained(RetainedTable::Views) => "retained_views",
            Self::Retained(RetainedTable::Revisions) => "retained_revisions",
            Self::Retained(RetainedTable::Applications) => "retained_applications",
            Self::Content => "content_ids",
            Self::ChangeObjects => "change_objects",
            Self::ViewEdges => "view_edges",
            Self::ViewLineage => "view_lineage",
        }
    }

    fn value_column(self) -> &'static str {
        match self {
            Self::ChangeObjects | Self::ViewLineage => "value",
            Self::Retained(_) | Self::Content | Self::ViewEdges => "NULL",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use object_store::memory::InMemory;
    use wheat_store::{ObjectKind, ObjectStoreAdapter, ObjectStoreError, StoredObject};

    use super::*;

    struct CountingStore {
        inner: ObjectStoreAdapter,
        content_map_reads: AtomicUsize,
    }

    #[async_trait]
    impl ImmutableObjectStore for CountingStore {
        async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
            let object = self.inner.get(id).await?;
            if object.kind == ObjectKind::ContentMapNode {
                self.content_map_reads.fetch_add(1, Ordering::Relaxed);
            }
            Ok(object)
        }

        async fn put_if_absent(&self, id: ObjectId, bytes: &[u8]) -> Result<(), ObjectStoreError> {
            self.inner.put_if_absent(id, bytes).await
        }

        async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
            self.inner.exists_many(ids).await
        }
    }

    fn content(index: u32) -> ContentId {
        ContentId::of(&index.to_le_bytes())
    }

    #[tokio::test]
    async fn content_build_matches_the_canonical_builder() {
        let objects = ObjectStoreAdapter::new(Arc::new(InMemory::new()), "content-build");
        let sets = ContentSetStore::new(&objects);
        for count in [0_u32, 1, 2, 300] {
            let mut accumulator = ContentAccumulator::new().unwrap();
            let transaction = accumulator.begin_page().unwrap();
            for index in 0..count {
                ContentAccumulator::insert_content(&transaction, content(index)).unwrap();
                // Duplicates are ignored.
                ContentAccumulator::insert_content(&transaction, content(index)).unwrap();
            }
            transaction.commit().unwrap();
            let actual = accumulator.build_content(&sets).await.unwrap();
            let expected = wheat_core::build_content_set((0..count).map(content), |_| {});
            assert_eq!(actual, expected, "{count} blobs");
        }
    }

    #[tokio::test]
    async fn each_view_reads_only_what_its_commit_changed() {
        const VIEWS: u32 = 40;
        let objects = CountingStore {
            inner: ObjectStoreAdapter::new(Arc::new(InMemory::new()), "view-content"),
            content_map_reads: AtomicUsize::new(0),
        };
        let maps = ContentMapStore::new(&objects);
        let empty = maps.empty_root().await.unwrap();
        let base = maps
            .update_batch(empty, (0..512).map(|index| (content(index), Some(1))))
            .await
            .unwrap();
        let mut views = Vec::new();
        for index in 0..VIEWS {
            let view = maps
                .update_batch(base, [(content(10_000 + index), Some(1))])
                .await
                .unwrap();
            views.push(view);
        }
        let mut accumulator = ContentAccumulator::new().unwrap();
        let transaction = accumulator.begin_page().unwrap();
        ContentAccumulator::insert_view_content(&transaction, &maps, empty, base)
            .await
            .unwrap();
        objects.content_map_reads.store(0, Ordering::Relaxed);
        for view in views {
            ContentAccumulator::insert_view_content(&transaction, &maps, base, view)
                .await
                .unwrap();
        }
        let reads = objects.content_map_reads.load(Ordering::Relaxed);
        transaction.commit().unwrap();

        let sets = ContentSetStore::new(&objects);
        let actual = accumulator.build_content(&sets).await.unwrap();
        let expected = wheat_core::build_content_set(
            (0..512)
                .chain((0..VIEWS).map(|index| 10_000 + index))
                .map(content),
            |_| {},
        );
        assert_eq!(actual, expected);
        // A diff reads the two roots and the one child on each side that changed; a
        // whole map of 512 blobs is over a hundred nodes.
        assert!(
            reads <= VIEWS as usize * 4,
            "{reads} content-map reads for {VIEWS} one-blob views"
        );
    }

    fn change(index: u32) -> ChangeId {
        ChangeId::from_import_identity(uuid::Uuid::nil(), &index.to_le_bytes())
    }

    fn view(index: u32) -> ViewId {
        ViewId::of_canonical_bytes(&index.to_le_bytes())
    }

    #[tokio::test]
    async fn change_map_build_matches_the_canonical_builder() {
        let objects = ObjectStoreAdapter::new(Arc::new(InMemory::new()), "change-map");
        for count in [0_u32, 1, 2, 300] {
            let entries = (0..count)
                .map(|index| {
                    (
                        change(index),
                        ChangeObjectId::of_canonical_bytes(&index.to_be_bytes()),
                    )
                })
                .collect::<Vec<_>>();
            let mut accumulator = ContentAccumulator::new().unwrap();
            let transaction = accumulator.begin_page().unwrap();
            for (change, object) in &entries {
                ContentAccumulator::insert_change_object(&transaction, *change, *object).unwrap();
            }
            transaction.commit().unwrap();
            let actual = accumulator.build_change_map(&objects).await.unwrap();
            let expected = wheat_core::build_change_map(entries, |_| {});
            assert_eq!(actual, expected, "{count} changes");
            // Every node was written, so the store reads the whole map back.
            let store = wheat_store::ChangeMapStore::new(&objects);
            if count > 0 {
                assert!(
                    store
                        .get(actual, change(count - 1))
                        .await
                        .unwrap()
                        .is_some()
                );
            }
        }
    }

    #[tokio::test]
    async fn view_lineage_build_matches_the_canonical_builder_and_the_store() {
        let objects = ObjectStoreAdapter::new(Arc::new(InMemory::new()), "view-lineage");
        let lineage = wheat_store::ViewLineageMapStore::new(&objects);
        // No edges, one, a parent with many children, and enough parents to span
        // several pages of the build.
        let shapes: [Vec<(ViewId, ViewId)>; 4] = [
            Vec::new(),
            vec![(view(0), view(1))],
            (1..200).map(|child| (view(0), view(child))).collect(),
            (0..700)
                .flat_map(|parent| {
                    (0..parent % 3 + 1)
                        .map(move |child| (view(parent), view(10_000 + parent * 4 + child)))
                })
                .collect(),
        ];
        for edges in shapes {
            let mut accumulator = ContentAccumulator::new().unwrap();
            let transaction = accumulator.begin_page().unwrap();
            for (parent, child) in &edges {
                ContentAccumulator::insert_view_edge(&transaction, *parent, *child).unwrap();
                // An edge recorded twice is kept once.
                ContentAccumulator::insert_view_edge(&transaction, *parent, *child).unwrap();
            }
            transaction.commit().unwrap();
            let actual = accumulator.build_view_lineage(&objects).await.unwrap();
            let expected = wheat_core::build_view_lineage_map(edges.iter().copied(), |_| {});
            assert_eq!(actual, expected, "{} edges", edges.len());
            let incremental = lineage
                .insert_edges(lineage.empty_root().await.unwrap(), edges.iter().copied())
                .await
                .unwrap();
            assert_eq!(actual, incremental, "{} edges", edges.len());
        }
    }
}
