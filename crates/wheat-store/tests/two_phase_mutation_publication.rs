use std::collections::BTreeSet;

use wheat_core::*;
use wheat_store::*;

fn exact(path: &str, bytes: &[u8]) -> RevisionEdits {
    let edit = EditRecord::new(
        path,
        EditOperation::ExactFile {
            expected: None,
            replacement: Some(FileValue {
                content: ContentId::of(bytes),
                kind: FileKind::Regular,
            }),
        },
    )
    .unwrap();
    let id = edit.id();
    RevisionEdits {
        edits: [(id, edit)].into(),
        transition: EditTransition {
            added: [id].into(),
            ..EditTransition::default()
        },
    }
}

fn proposal(id: ChangeId, path: &str, bytes: &[u8]) -> ChangeProposal {
    ChangeProposal {
        id,
        metadata: ChangeMetadata::default(),
        dependencies: BTreeSet::new(),
        revision_metadata: RevisionMetadata::default(),
        edits: exact(path, bytes),
    }
}

#[tokio::test]
async fn buffered_prepare_flush_finalize_rejects_stale_loser_and_supports_reapply() {
    let dir = tempfile::tempdir().unwrap();
    let durable = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    let repository = Repository::new(Tree::new());
    let base = repository.base_view().id;
    let initial = RepositoryPublisher::new(&durable, &content, &heads)
        .initialize(&repository)
        .await
        .unwrap();
    for bytes in [b"human".as_slice(), b"agent".as_slice()] {
        content.put(bytes).unwrap();
    }

    let batch = BatchObjectStore::new(&durable, 1_024, 4 * 1024 * 1024);
    let mutator = PersistedRepositoryMutator::new(&batch, &content, &heads);
    let human_id = ChangeId::from_bytes([1; 16]);
    let agent_id = ChangeId::from_bytes([2; 16]);
    let (human_mutation, human_outcome) = mutator
        .create(initial, base, base, proposal(human_id, "human", b"human"))
        .await
        .unwrap();
    let (agent_mutation, _) = mutator
        .create(initial, base, base, proposal(agent_id, "agent", b"agent"))
        .await
        .unwrap();

    let human = prepare_mutation_publication(&batch, &content, &heads, human_mutation)
        .await
        .unwrap();
    let agent = prepare_mutation_publication(&batch, &content, &heads, agent_mutation)
        .await
        .unwrap();
    assert_eq!(
        heads.read().unwrap(),
        initial,
        "prepare must not expose either actor"
    );
    assert!(
        durable.get(human.proposed().envelope.into()).await.is_err(),
        "envelopes remain buffered before flush"
    );

    batch.flush().await.unwrap();
    batch.flush().await.unwrap(); // An acknowledged flush is retry-safe.
    let winner = finalize_mutation_publication(human).await.unwrap();
    assert!(matches!(
        finalize_mutation_publication(agent).await,
        Err(RepositoryMutationError::Stale { expected, actual }) if expected == initial && actual == winner
    ));
    assert_eq!(heads.read().unwrap(), winner);

    // The losing agent reopens the winner and reapplies its independent intent.
    let winner_state = RepositoryReader::new(&durable, &content)
        .envelope(winner.envelope)
        .await
        .unwrap()
        .state;
    let reopened = RepositoryReader::new(&durable, &content)
        .hydrate(winner_state)
        .await
        .unwrap();
    assert_eq!(
        reopened.current_revision(human_outcome.resulting_view, human_id),
        Some(human_outcome.revision_id)
    );
    let effective = human_outcome.resulting_view;
    let retry_batch = BatchObjectStore::new(&durable, 1_024, 4 * 1024 * 1024);
    let retry_mutator = PersistedRepositoryMutator::new(&retry_batch, &content, &heads);
    let (retry, _) = retry_mutator
        .create(
            winner,
            base,
            effective,
            proposal(agent_id, "agent", b"agent"),
        )
        .await
        .unwrap();
    let retry = prepare_mutation_publication(&retry_batch, &content, &heads, retry)
        .await
        .unwrap();
    retry_batch.flush().await.unwrap();
    let final_head = finalize_mutation_publication(retry).await.unwrap();

    let state = RepositoryReader::new(&durable, &content)
        .envelope(final_head.envelope)
        .await
        .unwrap()
        .state;
    let hydrated = RepositoryReader::new(&durable, &content)
        .hydrate(state)
        .await
        .unwrap();
    let closure = hydrated.canonical_closure();
    assert!(closure.state.change_objects.contains_key(&human_id));
    assert!(closure.state.change_objects.contains_key(&agent_id));
    hydrated.validate().unwrap();
}
#[tokio::test]
async fn unflushed_prepared_mutation_cannot_advance_head() {
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    let repository = Repository::new(Tree::new());
    let base = repository.base_view().id;
    let initial = RepositoryPublisher::new(&objects, &content, &heads)
        .initialize(&repository)
        .await
        .unwrap();
    content.put(b"staged").unwrap();
    let batch = BatchObjectStore::new(&objects, 1_024, 4 * 1024 * 1024);
    let mutator = PersistedRepositoryMutator::new(&batch, &content, &heads);
    let (mutation, _) = mutator
        .create(
            initial,
            base,
            base,
            proposal(ChangeId::new(), "staged", b"staged"),
        )
        .await
        .unwrap();
    let publication = prepare_mutation_publication(&batch, &content, &heads, mutation)
        .await
        .unwrap();
    let proposed = publication.proposed();
    assert!(matches!(
        finalize_mutation_publication(publication).await,
        Err(RepositoryMutationError::Publication(
            RepositoryPublicationError::MissingObject(_)
        ))
    ));
    drop(batch);
    assert_eq!(heads.read().unwrap(), initial);
    assert!(objects.get(proposed.envelope.into()).await.is_err());
}

/// A transition replaces the state it was built on. Installed over a later head
/// it would drop what that head added.
#[tokio::test]
async fn a_mutation_cannot_be_published_over_a_head_it_was_not_built_on() {
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    let repository = Repository::new(Tree::new());
    let base = repository.base_view().id;
    let initial = RepositoryPublisher::new(&objects, &content, &heads)
        .initialize(&repository)
        .await
        .unwrap();
    content.put(b"early").unwrap();
    content.put(b"winner").unwrap();
    let mutator = PersistedRepositoryMutator::new(&objects, &content, &heads);
    let (early, _) = mutator
        .create(
            initial,
            base,
            base,
            proposal(ChangeId::new(), "early", b"early"),
        )
        .await
        .unwrap();
    let (winner, _) = mutator
        .create(
            initial,
            base,
            base,
            proposal(ChangeId::new(), "winner", b"winner"),
        )
        .await
        .unwrap();
    let current = mutator.publish(winner).await.unwrap();

    // The head it was built on is part of the mutation; the caller cannot name another.
    let refused = prepare_mutation_publication(&objects, &content, &heads, early).await;
    assert!(matches!(
        refused.err(),
        Some(RepositoryMutationError::Stale { expected, actual })
            if expected == initial && actual == current
    ));
    assert_eq!(heads.read().unwrap(), current);
}

#[tokio::test]
async fn prepared_mutation_advances_only_its_bound_destination_at_the_same_head() {
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("head"));
    let repository = Repository::new(Tree::new());
    let base = repository.base_view().id;
    let initial = RepositoryPublisher::new(&objects, &content, &heads)
        .initialize(&repository)
        .await
        .unwrap();

    let other = tempfile::tempdir().unwrap();
    let other_objects = LooseObjectStore::new(other.path().join("objects"));
    let other_content = ContentStore::new(other.path().join("content"));
    let other_heads = LocalPublicationStore::new(other.path().join("head"));
    let other_initial = RepositoryPublisher::new(&other_objects, &other_content, &other_heads)
        .initialize(&repository)
        .await
        .unwrap();
    assert_eq!(other_initial, initial);

    content.put(b"new content").unwrap();
    let mutator = PersistedRepositoryMutator::new(&objects, &content, &heads);
    let (mutation, _) = mutator
        .create(
            initial,
            base,
            base,
            proposal(ChangeId::new(), "new", b"new content"),
        )
        .await
        .unwrap();
    let prepared = prepare_mutation_publication(&objects, &content, &heads, mutation)
        .await
        .unwrap();
    let proposed = prepared.proposed();
    assert!(matches!(
        other_objects.get(proposed.envelope.into()).await,
        Err(ObjectStoreError::Missing(id)) if id == proposed.envelope.into()
    ));
    assert_eq!(heads.read().unwrap(), initial);
    assert_eq!(other_heads.read().unwrap(), initial);

    assert_eq!(
        finalize_mutation_publication(prepared).await.unwrap(),
        proposed
    );
    assert_eq!(heads.read().unwrap(), proposed);
    assert_eq!(other_heads.read().unwrap(), initial);
}

/// A prepared mutation names a state, not a place: whichever store publishes it
/// must itself hold what the transition adds.
#[tokio::test]
async fn a_mutation_prepared_in_another_store_is_admitted_from_the_publishing_one() {
    let repository = Repository::new(Tree::new());
    let base = repository.base_view().id;
    let store = async || {
        let dir = tempfile::tempdir().unwrap();
        let objects = LooseObjectStore::new(dir.path().join("objects"));
        let content = ContentStore::new(dir.path().join("content"));
        let heads = LocalPublicationStore::new(dir.path().join("head"));
        let head = RepositoryPublisher::new(&objects, &content, &heads)
            .initialize(&repository)
            .await
            .unwrap();
        (dir, objects, content, heads, head)
    };
    let (_dir, objects, content, heads, initial) = store().await;
    let (_other, other_objects, other_content, other_heads, other_initial) = store().await;
    assert_eq!(initial, other_initial);

    content.put(b"local").unwrap();
    let (mutation, _) = PersistedRepositoryMutator::new(&objects, &content, &heads)
        .create(
            initial,
            base,
            base,
            proposal(ChangeId::new(), "local", b"local"),
        )
        .await
        .unwrap();
    let refused = PersistedRepositoryMutator::new(&other_objects, &other_content, &other_heads)
        .publish(mutation)
        .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(other_heads.read().unwrap(), initial);
    assert_eq!(heads.read().unwrap(), initial);
}
