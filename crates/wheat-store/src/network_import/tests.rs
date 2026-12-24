use std::{collections::BTreeSet, fs};

use uuid::Uuid;
use wheat_core::{
    BundleManifestRecord, ContentId, FileKind, FileValue, Repository, Tree, ViewLabelManifestRecord,
};

use super::{Feed, ImportError, ImportLimits, add_content, validate_stage};
use crate::{
    ContentStoreError, LocalPublicationStore, ObjectStoreError, PackedObjectStore,
    RepositoryPublicationError, RepositoryPublisher,
    directory_fs::Directory,
    network_bundle::{CONTENT, CONTENT_LIST},
    publication_fault::capture,
};

#[tokio::test]
async fn final_stage_rejects_an_unlisted_pending_destination_root() {
    const BYTES: &[u8] = b"reachable from Foo's head, but not in its content listing";
    const DEVICE_FLUSH: &str = "durability.device-flush";

    let root = tempfile::tempdir().unwrap();
    let id = ContentId::of(BYTES);
    let bundle = root.path().join("foo");
    fs::create_dir_all(bundle.join(CONTENT_LIST)).unwrap();
    let payload = PackedObjectStore::open_deferred(bundle.join(CONTENT)).unwrap();
    let source = payload.content_store();
    assert_eq!(source.put(BYTES).unwrap(), id);

    let storage = root.path().join("stage-storage");
    let objects = PackedObjectStore::create(&storage).unwrap();
    let heads = LocalPublicationStore::new(root.path().join("head"));
    let repository = Repository::new(Tree::from([(
        "file".to_owned(),
        FileValue {
            content: id,
            kind: FileKind::Regular,
        },
    )]));
    let publisher = RepositoryPublisher::new(&objects, &source, &heads);
    let closure = publisher.prepare(&repository).await.unwrap();
    let envelope = publisher
        .stage_envelope(
            closure.state.id,
            &ViewLabelManifestRecord {
                labels: Default::default(),
            },
        )
        .await
        .unwrap();
    objects.close().unwrap();
    drop(source);
    payload.close().unwrap();

    // The content store and staged envelope both contain the root, but the
    // bundle's empty listing never offers it to the destination copy step.
    let manifest = BundleManifestRecord {
        network: Uuid::from_u128(1),
        repositories: vec![Uuid::from_u128(2)],
        files: Vec::new(),
        content_count: 0,
        content_bytes: 0,
        content_chunks: Vec::new(),
    };
    let bundle_dir = Directory::open(&bundle).unwrap();
    let feed = Feed::Bundle {
        bundle: &bundle,
        directory: &bundle_dir,
        manifest: &manifest,
    };

    // Find the terminal loose batch flush on a clean write, then fail just
    // that flush on a fresh store, after the loose leaf has been installed.
    let control =
        PackedObjectStore::create_with_loose_threshold(root.path().join("control"), 0).unwrap();
    let (result, sites) = capture(None, || control.content_store().put(BYTES));
    assert_eq!(result.unwrap(), id);
    let terminal = sites
        .iter()
        .rposition(|&site| site == DEVICE_FLUSH)
        .unwrap();
    control.close().unwrap();

    let destination = root.path().join("destination");
    let target = PackedObjectStore::create_with_loose_threshold(&destination, 0).unwrap();
    let content = target.content_store();
    let (result, observed) = capture(Some(terminal), || content.put(BYTES));
    assert_eq!(observed.get(..=terminal), sites.get(..=terminal));
    assert!(
        matches!(&result, Err(ContentStoreError::Io(error)) if error.to_string().contains(DEVICE_FLUSH)),
        "the terminal flush must fail: {result:?}"
    );
    assert_eq!(content.get(id).unwrap(), BYTES);
    assert_eq!(target.stored_bytes().unwrap().loose_content, 0);

    add_content(&content, &feed, ImportLimits::default())
        .await
        .expect("an omitted root must reach final-stage validation");
    let pending = validate_stage(&storage, BTreeSet::from([envelope]), &content).await;
    assert_eq!(target.stored_bytes().unwrap().loose_content, 0);
    drop(content);
    assert!(matches!(
        target.close(),
        Err(ObjectStoreError::Integrity(_))
    ));

    // Reopening settles exactly the same leaf. The same stage now succeeds,
    // even though the bundle inventory still does not list the root.
    let target = PackedObjectStore::open(&destination).unwrap();
    let content = target.content_store();
    assert!(target.stored_bytes().unwrap().loose_content > 0);
    add_content(&content, &feed, ImportLimits::default())
        .await
        .unwrap();
    validate_stage(&storage, BTreeSet::from([envelope]), &content)
        .await
        .expect("an unlisted but settled destination root satisfies the staged head");
    drop(content);
    target.close().unwrap();

    assert!(
        matches!(
            pending,
            Err(ImportError::Repository(
                RepositoryPublicationError::Content(_)
            ))
        ),
        "final-stage validation must refuse a readable but unsettled root: {pending:?}"
    );
}
