//! Writing to a fork network's store outside a publish, as a fork joining its
//! upstream's network does: a quiesce waits for the writer, and refuses new ones.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use wheat_server::network::{AcquireNetworkWriterError, OpenNetworks};
use wheat_server::quiesce::Quiesced;
use wheat_server::registry::RepositoryEntry;
use wheat_store::{
    ImmutableObjectStore, LocalPublicationStore, MerkleTreeStore, ObjectStoreError,
    PackedObjectStore, RepositoryStore,
};

fn opener(
    directory: &Path,
) -> impl FnOnce() -> Result<Box<dyn RepositoryStore>, ObjectStoreError> + use<> {
    let directory = directory.join("storage");
    move || Ok(Box::new(PackedObjectStore::open(directory)?) as Box<dyn RepositoryStore>)
}

/// A repository of the network `key` of `networks`, open already.
fn repository(networks: &OpenNetworks<u32>, directory: &Path) -> Arc<RepositoryEntry> {
    let network = networks
        .open(&1, || -> Result<_, ObjectStoreError> {
            panic!("the network is open already")
        })
        .unwrap();
    Arc::new(RepositoryEntry::in_network(
        network,
        LocalPublicationStore::new(directory.join("repository.head")),
    ))
}

#[tokio::test]
async fn a_network_writer_holds_off_a_quiesce_until_it_is_dropped() {
    let directory = tempfile::tempdir().unwrap();
    drop(PackedObjectStore::create(directory.path().join("storage")).unwrap());
    let networks = OpenNetworks::default();
    let writer = networks
        .acquire_network_writer(&1, opener(directory.path()))
        .unwrap();
    let entry = repository(&networks, directory.path());

    let mut hold = Box::pin(Quiesced::hold(Arc::clone(&entry)));
    assert!(
        futures::poll!(&mut hold).is_pending(),
        "the writer is writing"
    );
    // Refused, though the quiesce is not ready yet: it is waiting for the writer.
    assert!(entry.network.is_quiesced());
    let refused = networks.acquire_network_writer(&1, opener(directory.path()));
    assert!(
        matches!(refused, Err(AcquireNetworkWriterError::Quiesced { .. })),
        "{refused:?}"
    );
    assert!(
        futures::poll!(&mut hold).is_pending(),
        "the writer is writing"
    );

    drop(writer);
    let held = tokio::time::timeout(Duration::from_secs(30), hold)
        .await
        .expect("the quiesce is ready once the writer is dropped");
    held.expect(Duration::from_secs(600));
    match networks.acquire_network_writer(&1, opener(directory.path())) {
        Err(AcquireNetworkWriterError::Quiesced {
            retry_after: Some(left),
        }) => assert!(left <= Duration::from_secs(600)),
        other => panic!("a quiesced network says how long it expects: {other:?}"),
    }

    drop(held);
    drop(
        networks
            .acquire_network_writer(&1, opener(directory.path()))
            .expect("the network takes writes again"),
    );
}

#[tokio::test]
async fn a_network_writer_writes_to_the_network_and_keeps_it_open() {
    let directory = tempfile::tempdir().unwrap();
    drop(PackedObjectStore::create(directory.path().join("storage")).unwrap());
    let networks = OpenNetworks::default();
    let writer = networks
        .acquire_network_writer(&1, opener(directory.path()))
        .unwrap();
    let tree = MerkleTreeStore::new(writer.objects())
        .empty_root()
        .await
        .unwrap();
    let content = writer.content().put(b"brought by a fork").unwrap();

    // Repositories of the network see what it wrote.
    let entry = repository(&networks, directory.path());
    assert_eq!(
        entry.network.exists_many(&[tree.into()]).await.unwrap(),
        [true]
    );
    assert_eq!(
        entry.network.content.get(content).unwrap(),
        b"brought by a fork"
    );

    // The writer alone keeps the network, and its store, open.
    drop(entry);
    assert_eq!(networks.len(), 1);
    assert!(PackedObjectStore::open(directory.path().join("storage")).is_err());
    drop(writer);
    assert!(networks.is_empty());
    drop(PackedObjectStore::open(directory.path().join("storage")).unwrap());
}

#[tokio::test]
async fn a_network_that_does_not_open_gives_no_writer() {
    let networks = OpenNetworks::<u32>::default();
    let refused = networks.acquire_network_writer(&1, || {
        Err::<Box<dyn RepositoryStore>, _>(ObjectStoreError::Io(std::io::Error::other("gone")))
    });
    assert!(
        matches!(refused, Err(AcquireNetworkWriterError::Open(_))),
        "{refused:?}"
    );
    assert!(networks.is_empty());
}
