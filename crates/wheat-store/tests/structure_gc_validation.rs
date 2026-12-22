//! Compare pool validation with the original oracle: full semantic validation of
//! each distinct envelope, in repository-key order, with no cross-head evidence.

use std::collections::BTreeSet;

use wheat_core::{
    ApplicationContext, ChangeId, Repository, RepositoryEnvelopeId, RepositoryEnvelopeRecord,
    RepositoryStateRecord, RetainedSetId, Tree, ViewId, ViewLabelManifestRecord,
};
use wheat_store::{
    ChangeMapStore, ContentStore, Durability, ImmutableObjectStore, LocalPublicationStore,
    NetworkStore, PackedObjectStore, PoolHeads, RepositoryPublisher, RepositoryReader,
    RepositoryStore, SeparateRepositoryStore, StructureCollectionError, validate_heads,
};

type Pool = NetworkStore<PackedObjectStore, SeparateRepositoryStore<PackedObjectStore>>;

struct Fixture {
    pool: Pool,
    content: ContentStore,
    publication: LocalPublicationStore,
    _directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let objects = PackedObjectStore::open_deferred(directory.path().join("objects")).unwrap();
        let content =
            ContentStore::with_durability(directory.path().join("content"), Durability::Deferred);
        Self {
            pool: NetworkStore::new(
                objects.clone(),
                SeparateRepositoryStore::new(objects, content.clone()),
            ),
            content,
            publication: LocalPublicationStore::with_durability(
                directory.path().join("head"),
                Durability::Deferred,
            ),
            _directory: directory,
        }
    }

    fn reader(&self) -> RepositoryReader<'_, Pool> {
        RepositoryReader::new(&self.pool, &self.content)
    }

    fn publisher(&self) -> RepositoryPublisher<'_, Pool, LocalPublicationStore> {
        RepositoryPublisher::new(&self.pool, &self.content, &self.publication)
    }

    fn extend(
        &self,
        repo: &mut Repository,
        mut tip: ViewId,
        ids: impl IntoIterator<Item = u8>,
    ) -> ViewId {
        let base = repo.base_view().id;
        for id in ids {
            let bytes = [id];
            self.content.put(&bytes).unwrap();
            tip = repo
                .create_change_with_id(
                    base,
                    tip,
                    ChangeId::from_bytes([id; 16]),
                    [],
                    crate::support::exact(&format!("file-{id}"), None, &bytes),
                    ApplicationContext::new(&self.content),
                )
                .unwrap()
                .resulting_view;
        }
        tip
    }

    async fn stage(&self, repo: &Repository, tip: ViewId) -> RepositoryEnvelopeId {
        let state = self.publisher().prepare(repo).await.unwrap().state.id;
        let labels = ViewLabelManifestRecord::new([("main", tip)]).unwrap();
        self.publisher()
            .stage_envelope(state, &labels)
            .await
            .unwrap()
    }

    async fn replace_state(
        &self,
        head: RepositoryEnvelopeId,
        state: RepositoryStateRecord,
    ) -> RepositoryEnvelopeId {
        let envelope = RepositoryEnvelopeRecord {
            state: state.id(),
            ..self.reader().envelope(head).await.unwrap()
        };
        self.pool
            .put_if_absent(state.id().into(), &state.canonical_bytes())
            .await
            .unwrap();
        self.pool
            .put_if_absent(envelope.id().into(), &envelope.canonical_bytes())
            .await
            .unwrap();
        envelope.id()
    }
}

async fn original(
    store: &impl RepositoryStore,
    heads: &PoolHeads<usize>,
) -> Result<usize, RepositoryEnvelopeId> {
    let content = store.content_store();
    let reader = RepositoryReader::new(store, &content);
    let mut seen = BTreeSet::new();
    for &head in heads.values() {
        if seen.insert(head) {
            reader.validate_envelope(head).await.map_err(|_| head)?;
        }
    }
    Ok(seen.len())
}

async fn compare(
    pool: &Pool,
    heads: &[RepositoryEnvelopeId],
    expected: Result<usize, RepositoryEnvelopeId>,
) {
    let heads = heads.iter().copied().enumerate().collect();
    assert_eq!(original(pool, &heads).await, expected, "fixture oracle");
    let actual = validate_heads(pool, heads)
        .await
        .map(|heads| heads.validated())
        .map_err(|error| match error {
            StructureCollectionError::Invalid { head, .. } => head,
            other => panic!("unexpected collection error: {other}"),
        });
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn shared_and_divergent_heads_match_independent_full_validation() {
    let fixture = Fixture::new();
    let mut common = Repository::new(Tree::new());
    let base = common.base_view().id;
    let tip = fixture.extend(&mut common, base, 1..=12);
    let ancestor = fixture.stage(&common, tip).await;
    let mut heads = vec![ancestor];
    for fork in 0..4 {
        let mut repo = common.clone();
        let leaf = fixture.extend(&mut repo, tip, 20 + fork * 3..23 + fork * 3);
        heads.push(fixture.stage(&repo, leaf).await);
    }
    compare(&fixture.pool, &heads[1..], Ok(4)).await;
    heads.reverse();
    heads.push(heads[0]);
    compare(&fixture.pool, &heads, Ok(5)).await;

    let mut divergent = Vec::new();
    for branch in 0..5 {
        let mut repo = Repository::new(Tree::new());
        let tip = fixture.extend(&mut repo, base, 40 + branch * 4..44 + branch * 4);
        divergent.push(fixture.stage(&repo, tip).await);
    }
    compare(&fixture.pool, &divergent, Ok(5)).await;
}

#[tokio::test]
async fn shared_history_does_not_hide_corrupt_heads() {
    let fixture = Fixture::new();
    let mut repo = Repository::new(Tree::new());
    let base = repo.base_view().id;
    let tip = fixture.extend(&mut repo, base, 1..=8);
    let good = fixture.stage(&repo, tip).await;
    let next_tip = fixture.extend(&mut repo, tip, [9]);
    let next = fixture.stage(&repo, next_tip).await;
    let envelope = fixture.reader().envelope(next).await.unwrap();
    let state = fixture.reader().state(envelope.state).await.unwrap();

    // The records' bytes and IDs are valid, but their relationships are not.
    let empty_changes = ChangeMapStore::new(&fixture.pool)
        .empty_root()
        .await
        .unwrap();
    let wrong_map = fixture
        .replace_state(
            next,
            RepositoryStateRecord {
                changes: empty_changes,
                ..state
            },
        )
        .await;
    let dangling_labels =
        ViewLabelManifestRecord::new([("main", ViewId::from_digest([91; 32]))]).unwrap();
    let wrong_labels = fixture
        .publisher()
        .stage_envelope(envelope.state, &dangling_labels)
        .await
        .unwrap();
    let no_envelope = RepositoryEnvelopeId::from_digest([92; 32]);
    let missing_inventory = fixture
        .replace_state(
            next,
            RepositoryStateRecord {
                retained_views: RetainedSetId::from_digest([93; 32]),
                ..state
            },
        )
        .await;

    for bad in [wrong_map, wrong_labels, no_envelope, missing_inventory] {
        compare(&fixture.pool, &[good, next, bad, good], Err(bad)).await;
        compare(&fixture.pool, &[bad, next, good], Err(bad)).await;
    }
}
