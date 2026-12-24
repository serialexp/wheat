use async_trait::async_trait;
use std::fs;
use wheat_core::*;
use wheat_store::*;

fn edit(
    expected: Option<&[u8]>,
    value: &[u8],
    removed: impl IntoIterator<Item = EditId>,
) -> RevisionEdits {
    let record = EditRecord::new(
        "file",
        EditOperation::ExactFile {
            expected: expected.map(|bytes| FileValue {
                content: ContentId::of(bytes),
                kind: FileKind::Regular,
            }),
            replacement: Some(FileValue {
                content: ContentId::of(value),
                kind: FileKind::Regular,
            }),
        },
    )
    .unwrap();
    let id = record.id();
    RevisionEdits {
        edits: [(id, record)].into(),
        transition: EditTransition {
            added: [id].into(),
            removed: removed.into_iter().collect(),
            ..EditTransition::default()
        },
    }
}

fn predecessor_edits(repo: &Repository, revision: RevisionId) -> Vec<EditId> {
    repo.revision(revision)
        .unwrap()
        .edits()
        .keys()
        .copied()
        .collect()
}

struct ClaimsPresent(LooseObjectStore);
#[async_trait]
impl ImmutableObjectStore for ClaimsPresent {
    fn structural_publication_store(&self) -> Option<&dyn wheat_store::StructuralPublicationStore> {
        self.0.structural_publication_store()
    }

    async fn put_if_absent(&self, id: ObjectId, bytes: &[u8]) -> Result<(), ObjectStoreError> {
        self.0.put_if_absent(id, bytes).await
    }
    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        self.0.get(id).await
    }
    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        Ok(vec![true; ids.len()])
    }
}

#[tokio::test]
async fn root_publication_rejects_missing_descendant_even_when_head_requests_claim_presence() {
    let dir = tempfile::tempdir().unwrap();
    let objects = ClaimsPresent(LooseObjectStore::new(dir.path().join("objects")));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    content.put(b"hello").unwrap();
    let mut repo = Repository::new(Tree::new());
    let basis = repo.base_view().id;
    repo.create_change(
        basis,
        basis,
        [],
        edit(None, b"hello", []),
        ApplicationContext::new(&content),
    )
    .unwrap();
    let closure = repo.canonical_closure();
    for object in &closure.objects {
        objects
            .put_if_absent(object.id, &object.bytes)
            .await
            .unwrap();
    }
    let victim = closure
        .objects
        .iter()
        .find(|object| {
            wheat_core::validate_canonical_object(&object.bytes)
                == Ok(wheat_core::CanonicalObjectKind::Tree)
        })
        .unwrap();
    fs::remove_file(objects.0.path(victim.id)).unwrap();
    let publisher = RepositoryPublisher::new(&objects, &content, &heads);
    assert!(publisher.initialize_root(closure.state.id).await.is_err());
    assert!(matches!(heads.read(), Err(PublicationError::Missing)));
    objects
        .put_if_absent(victim.id, &victim.bytes)
        .await
        .unwrap();
    assert!(publisher.initialize_root(closure.state.id).await.is_ok());
}

#[tokio::test]
async fn prepared_initial_head_initializes_only_its_bound_destination() {
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    let publisher = RepositoryPublisher::new(&objects, &content, &heads);
    let closure = publisher
        .prepare(&Repository::new(Tree::new()))
        .await
        .unwrap();
    let labels = ViewLabelManifestRecord {
        labels: Default::default(),
    };
    let envelope = publisher
        .stage_envelope(closure.state.id, &labels)
        .await
        .unwrap();
    let proposed = RepositoryHead::initial(envelope);

    let other = tempfile::tempdir().unwrap();
    let other_objects = LooseObjectStore::new(other.path().join("objects"));
    let other_heads = LocalPublicationStore::new(other.path().join("head"));
    assert!(matches!(heads.read(), Err(PublicationError::Missing)));
    assert!(matches!(other_heads.read(), Err(PublicationError::Missing)));
    assert!(matches!(
        other_objects.get(envelope.into()).await,
        Err(ObjectStoreError::Missing(id)) if id == envelope.into()
    ));

    let prepared = publisher
        .prepare_initial_head(proposed, |_| {})
        .await
        .unwrap();
    assert_eq!(prepared.initialize().unwrap(), proposed);
    assert_eq!(heads.read().unwrap(), proposed);
    assert!(matches!(other_heads.read(), Err(PublicationError::Missing)));
}

/// Preparing a first head reserves nothing: whichever is installed first stays.
#[tokio::test]
async fn a_prepared_initial_head_cannot_replace_one_installed_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    let publisher = RepositoryPublisher::new(&objects, &content, &heads);
    let repository = Repository::new(Tree::new());
    let closure = publisher.prepare(&repository).await.unwrap();
    let unlabelled = ViewLabelManifestRecord {
        labels: Default::default(),
    };
    let labelled = ViewLabelManifestRecord::new([("main", repository.base_view().id)]).unwrap();
    let late = publisher
        .stage_envelope(closure.state.id, &unlabelled)
        .await
        .unwrap();
    let winner = publisher
        .stage_envelope(closure.state.id, &labelled)
        .await
        .unwrap();

    let prepared = publisher
        .prepare_initial_head(RepositoryHead::initial(late), |_| {})
        .await
        .unwrap();
    let installed = publisher.initialize_envelope(winner).await.unwrap();

    let refused = prepared.initialize();
    assert!(
        matches!(
            refused,
            Err(RepositoryPublicationError::Head(PublicationError::Stale {
                expected,
                actual,
            })) if expected == RepositoryHead::initial(late) && actual == installed
        ),
        "{refused:?}"
    );
    assert_eq!(heads.read().unwrap(), installed);
}

#[tokio::test]
async fn reopen_and_publish_only_persisted_roots_without_repository() {
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    content.put(b"first").unwrap();
    content.put(b"second").unwrap();
    let (first, second) = {
        let mut repo = Repository::new(Tree::new());
        let basis = repo.base_view().id;
        let (change, outcome) = repo
            .create_change(
                basis,
                basis,
                [],
                edit(None, b"first", []),
                ApplicationContext::new(&content),
            )
            .unwrap();
        let publisher = RepositoryPublisher::new(&objects, &content, &heads);
        let first = publisher.prepare(&repo).await.unwrap().state.id;
        let removed = predecessor_edits(&repo, outcome.revision_id);
        repo.revise_change(
            basis,
            outcome.resulting_view,
            change,
            outcome.revision_id,
            edit(None, b"second", removed),
            ApplicationContext::new(&content),
        )
        .unwrap();
        let second = publisher.prepare(&repo).await.unwrap().state.id;
        (first, second)
    };
    let reopened = LooseObjectStore::new(dir.path().join("objects"));
    let publisher = RepositoryPublisher::new(&reopened, &content, &heads);
    let initial = publisher.initialize_root(first).await.unwrap();
    let next = publisher.publish_root(initial, second).await.unwrap();
    let envelope = RepositoryReader::new(&reopened, &content)
        .envelope(next.envelope)
        .await
        .unwrap();
    assert_eq!(envelope.state, second);
    assert!(matches!(
        publisher.publish_root(initial, first).await,
        Err(RepositoryPublicationError::Head(
            PublicationError::Stale { .. }
        ))
    ));
    assert_eq!(heads.read().unwrap(), next);
}

#[tokio::test]
async fn conflicted_history_retains_conflict_terms_and_rejects_incomplete_aggregate() {
    use wheat_core::{build_content_set, decode_repository_state_record};
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    for bytes in [b"base".as_slice(), b"a1", b"b1", b"a2"] {
        content.put(bytes).unwrap();
    }
    let mut repo = Repository::new(Tree::from([(
        "file".into(),
        wheat_core::FileValue {
            content: ContentId::of(b"base"),
            kind: wheat_core::FileKind::Regular,
        },
    )]));
    let basis = repo.base_view().id;
    let (a, first) = repo
        .create_change(
            basis,
            basis,
            [],
            edit(Some(b"base"), b"a1", []),
            ApplicationContext::new(&content),
        )
        .unwrap();
    let (_, second) = repo
        .create_change(
            basis,
            first.resulting_view,
            [a],
            edit(Some(b"a1"), b"b1", []),
            ApplicationContext::new(&content),
        )
        .unwrap();
    let removed = predecessor_edits(&repo, first.revision_id);
    repo.revise_change(
        basis,
        second.resulting_view,
        a,
        first.revision_id,
        edit(Some(b"base"), b"a2", removed),
        ApplicationContext::new(&content),
    )
    .unwrap();
    let publisher = RepositoryPublisher::new(&objects, &content, &heads);
    let closure = publisher.prepare(&repo).await.unwrap();
    drop(repo);
    let reader = RepositoryReader::new(&objects, &content);
    reader.validate_complete(closure.state.id).await.unwrap();
    let initial = publisher.initialize_root(closure.state.id).await.unwrap();
    let mut state = decode_repository_state_record(&closure.state.canonical_bytes()).unwrap();
    let mut nodes = Vec::new();
    let incomplete = build_content_set([ContentId::of(b"base"), ContentId::of(b"a2")], |object| {
        nodes.push(object)
    });
    for node in nodes {
        objects.put_if_absent(node.id, &node.bytes).await.unwrap();
    }
    state.required_content = incomplete;
    objects
        .put_if_absent(state.id().into(), &state.canonical_bytes())
        .await
        .unwrap();
    assert!(publisher.publish_root(initial, state.id()).await.is_err());
    assert_eq!(heads.read().unwrap(), initial);
}

#[tokio::test]
async fn ordinary_publication_cannot_discard_history() {
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    content.put(b"retained").unwrap();
    let mut repo = Repository::new(Tree::new());
    let basis = repo.base_view().id;
    repo.create_change(
        basis,
        basis,
        [],
        edit(None, b"retained", []),
        ApplicationContext::new(&content),
    )
    .unwrap();
    let publisher = RepositoryPublisher::new(&objects, &content, &heads);
    let initial = publisher.initialize(&repo).await.unwrap();
    let unrelated = Repository::new(Tree::new());
    let root = publisher.prepare(&unrelated).await.unwrap().state.id;
    assert!(publisher.publish_root(initial, root).await.is_err());
    assert!(publisher.publish(initial, &unrelated).await.is_err());
    assert_eq!(heads.read().unwrap(), initial);
}
