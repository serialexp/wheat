//! Pool GC: a pool that has been published to twice holds the first publish's
//! envelope and label manifest, and nothing reaches them. The dry run counts them;
//! the collection removes them.

use std::path::Path;

use crate::support;

use wheat_core::{ApplicationContext, ObjectId, Repository, RepositoryEnvelopeId, Tree};
use wheat_store::{
    CollectableStructure, ContentStore, ImmutableObjectStore, LocalPublicationStore,
    ObjectStoreError, PackedObjectStore, PinnedObjects, PoolHeads, RepositoryPublisher,
    RepositoryReader, RepositoryStore, SnapshotLimits, StoredInventory, StoredRecord,
    StructureCollection, StructureCollectionError, analyze_structure, collect_structure,
    validate_heads,
};

/// Pool GC as a server runs it, with no head moving between its two steps: `heads`
/// validated, then collected.
async fn collect<S: RepositoryStore>(
    store: &S,
    heads: &[RepositoryEnvelopeId],
) -> Result<StructureCollection, StructureCollectionError> {
    let heads: PoolHeads<usize> = heads.iter().copied().enumerate().collect();
    let validated = validate_heads(store, heads.clone()).await?;
    collect_structure(store, &validated, &heads, SnapshotLimits::default()).await
}

async fn pool() -> (
    tempfile::TempDir,
    PackedObjectStore,
    RepositoryEnvelopeId,
    RepositoryEnvelopeId,
) {
    let dir = tempfile::tempdir().unwrap();
    let objects = PackedObjectStore::create(dir.path().join("storage")).unwrap();
    let content = ContentStore::new(dir.path().join("content"));
    publish_twice(dir, objects, &content).await
}

/// A pool whose objects all live in files of their own, and whose content it keeps
/// beside them, as a single repository's store does.
async fn loose_pool() -> (
    tempfile::TempDir,
    PackedObjectStore,
    RepositoryEnvelopeId,
    RepositoryEnvelopeId,
) {
    let dir = tempfile::tempdir().unwrap();
    let objects =
        PackedObjectStore::create_with_loose_threshold(dir.path().join("storage"), 0).unwrap();
    let content = objects.content_store();
    publish_twice(dir, objects, &content).await
}

async fn publish_twice(
    dir: tempfile::TempDir,
    objects: PackedObjectStore,
    content: &ContentStore,
) -> (
    tempfile::TempDir,
    PackedObjectStore,
    RepositoryEnvelopeId,
    RepositoryEnvelopeId,
) {
    let heads = LocalPublicationStore::new(dir.path().join("repository.head"));
    let mut repo = Repository::new(Tree::new());
    let base = repo.base_view().id;
    let publisher = RepositoryPublisher::new(&objects, content, &heads);
    let first = publisher.initialize(&repo).await.unwrap();
    let id = content.put(b"hello").unwrap();
    let bytes = content.get(id).unwrap();
    repo.create_change(
        base,
        base,
        [],
        support::exact("a", None, &bytes),
        ApplicationContext::new(content),
    )
    .unwrap();
    let second = publisher.publish(first, &repo).await.unwrap();
    (dir, objects, first.envelope, second.envelope)
}

#[tokio::test]
async fn superseded_publishes_are_counted_unreachable() {
    let (_dir, objects, first, second) = pool().await;

    let report = analyze_structure(&objects, &objects, &[second], SnapshotLimits::default())
        .await
        .unwrap();
    assert_eq!(report.roots, 1);
    assert_eq!(report.unlisted, 0);
    assert!(report.total_reachable().records > 0);
    let unreachable = report.total_unreachable();
    assert!(
        unreachable.records >= 2,
        "the old envelope and its manifest"
    );
    assert!(unreachable.bytes > 0);

    // Keeping the first head as a root reaches everything that was only its own.
    let both = analyze_structure(
        &objects,
        &objects,
        &[first, second],
        SnapshotLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(both.total_unreachable().records, 0);
    assert_eq!(
        both.total_reachable().records,
        report.total_reachable().records + unreachable.records
    );
}

#[tokio::test]
async fn the_inventory_lists_each_object_once() {
    let (_dir, objects, _first, second) = pool().await;
    let mut listed = Vec::new();
    objects
        .for_each_record(&mut |record| {
            if let StoredRecord::Object { id, .. } = record {
                listed.push(id);
            }
        })
        .unwrap();
    let total = listed.len();
    listed.sort();
    listed.dedup();
    assert_eq!(listed.len(), total);
    let report = analyze_structure(&objects, &objects, &[second], SnapshotLimits::default())
        .await
        .unwrap();
    assert_eq!(
        report.total_reachable().records + report.total_unreachable().records,
        total as u64
    );
}
fn missing(result: Result<wheat_store::StoredObject, ObjectStoreError>) -> bool {
    matches!(result, Err(ObjectStoreError::Missing(_)))
}

/// The names of the files directly in `directory`, sorted.
fn files_in(directory: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(directory)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Every file under `directory`, at any depth.
fn count_files(directory: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    entries
        .map(|entry| {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                count_files(&entry.path())
            } else {
                1
            }
        })
        .sum()
}

#[tokio::test]
async fn a_collection_removes_what_no_head_reaches() {
    let (dir, objects, first, second) = pool().await;
    let content = ContentStore::new(dir.path().join("content"));
    let before = analyze_structure(&objects, &objects, &[second], SnapshotLimits::default())
        .await
        .unwrap();

    // The pool's own content store does not hold the repository's content, which a
    // collection's validation reads; give it the one that does.
    let store = wheat_store::NetworkStore::new(
        objects.clone(),
        wheat_store::SeparateRepositoryStore::new(objects.clone(), content.clone()),
    );
    let collection = collect(&store, &[second]).await.unwrap();
    assert_eq!(collection.roots, 1);
    assert_eq!(collection.marked, before.total_reachable().records);
    assert_eq!(
        collection.sweep.objects_dropped,
        before.total_unreachable().records
    );
    assert_eq!(
        collection.sweep.object_bytes_dropped,
        before.total_unreachable().bytes
    );
    assert_eq!(
        collection.sweep.objects_kept,
        before.total_reachable().records
    );
    assert!(collection.sweep.segment_bytes_after < collection.sweep.segment_bytes_before);

    assert!(missing(objects.get(ObjectId::from(first)).await));
    let after = analyze_structure(&objects, &objects, &[second], SnapshotLimits::default())
        .await
        .unwrap();
    assert_eq!(after.total_unreachable().records, 0);
    assert_eq!(after.total_reachable(), before.total_reachable());
    RepositoryReader::new(&objects, &content)
        .validate_envelope(second)
        .await
        .unwrap();

    // The old segments are gone once nothing pins them, and the collection holds
    // after the store is opened again.
    drop(store);
    let segments = dir.path().join("storage/packed/segments");
    assert_eq!(
        files_in(&segments).len() as u64,
        collection.sweep.segments_after
    );
    objects.close().unwrap();
    let objects = PackedObjectStore::open(dir.path().join("storage")).unwrap();
    assert!(missing(objects.get(ObjectId::from(first)).await));
    RepositoryReader::new(&objects, &content)
        .validate_envelope(second)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_pin_reads_what_a_later_sweep_removed_until_it_is_dropped() {
    let (dir, objects, first, second) = pool().await;
    let content = ContentStore::new(dir.path().join("content"));
    let store = wheat_store::NetworkStore::new(
        objects.clone(),
        wheat_store::SeparateRepositoryStore::new(objects.clone(), content.clone()),
    );
    let segments = dir.path().join("storage/packed/segments");
    let pin = objects.pin();
    let unpinned_before = objects.pin();
    drop(unpinned_before);

    let collection = collect(&store, &[second]).await.unwrap();
    let pinned = PinnedObjects::new(&objects, Some(pin));
    let envelope = pinned.get(ObjectId::from(first)).await.unwrap();
    assert_eq!(envelope.id, ObjectId::from(first));
    assert_eq!(
        pinned.exists_many(&[ObjectId::from(first)]).await.unwrap(),
        [true]
    );
    // A pin taken after the sweep does not see what it removed.
    let later = PinnedObjects::new(&objects, Some(objects.pin()));
    assert!(missing(later.get(ObjectId::from(first)).await));
    assert!(missing(objects.get(ObjectId::from(first)).await));
    let pinned_files = files_in(&segments).len() as u64;
    assert_eq!(
        pinned_files,
        collection.sweep.segments_after + collection.sweep.segments_before
    );

    drop(pinned);
    assert_eq!(
        files_in(&segments).len() as u64,
        collection.sweep.segments_after
    );
}

#[tokio::test]
async fn an_original_pin_reads_a_loose_object_retired_after_many_sweeps() {
    let (dir, objects, first, second) = loose_pool().await;
    let id = ObjectId::from(first);
    let retired = dir.path().join("storage/retired");
    let pinned = PinnedObjects::new(&objects, Some(objects.pin()));
    let expected = pinned.get(id).await.unwrap().canonical_bytes;
    let mut retained_files = 0;
    let mut retained_bytes = 0;
    let mut retired_segments = 0;
    let mut retired_segment_bytes = 0;

    for sweep in 1..=100 {
        // Force each overlapping sweep to retire an independent loose file.
        let tree = wheat_core::DirectoryNode::new([(
            format!("unreachable-{sweep}"),
            wheat_core::DirectoryEntry::File(wheat_core::FileValue {
                content: wheat_core::ContentId::of(b"unused"),
                kind: wheat_core::FileKind::Regular,
            }),
        )])
        .unwrap();
        let bytes = tree.canonical_bytes();
        let garbage = ObjectId::of_canonical_bytes(&bytes);
        objects.put_if_absent(garbage, &bytes).await.unwrap();
        let roots: &[_] = if sweep == 100 {
            &[second]
        } else {
            &[first, second]
        };
        let report = collect(&objects, roots).await.unwrap().sweep;
        assert!(report.loose_objects_retired > 0);
        retained_files += report.loose_objects_retired as usize;
        retained_bytes += report.loose_object_bytes_retired;
        retired_segments += report.segments_before as usize;
        retired_segment_bytes += report.segment_bytes_before;
        assert!(missing(objects.get(garbage).await));
        if [1, 10, 100].contains(&sweep) {
            assert_eq!(files_in(&retired).len(), sweep);
            assert_eq!(count_files(&retired), retained_files);
            assert_eq!(disk_file_bytes(&retired), retained_bytes);
            let segments = dir.path().join("storage/packed/segments");
            assert_eq!(
                files_in(&segments).len(),
                retired_segments + report.segments_after as usize
            );
            assert_eq!(
                disk_file_bytes(&segments),
                retired_segment_bytes + report.segment_bytes_after
            );
            #[cfg(target_os = "linux")]
            {
                let descriptors = std::fs::read_dir("/proc/self/fd")
                    .unwrap()
                    .filter(|fd| {
                        fd.as_ref()
                            .ok()
                            .and_then(|fd| std::fs::read_link(fd.path()).ok())
                            .is_some_and(|path| path.starts_with(&retired))
                    })
                    .count();
                assert_eq!(
                    descriptors,
                    2 * sweep,
                    "one parent and one child per loose retirement"
                );
                let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
                assert!(!maps.contains(retired.to_str().unwrap()));
            }
            eprintln!(
                "{sweep} overlapping sweeps: {retained_files} loose files / {retained_bytes} bytes; {retired_segments} segments / {retired_segment_bytes} bytes"
            );
        }
        if sweep < 100 {
            assert_eq!(objects.get(id).await.unwrap().canonical_bytes, expected);
        }
    }
    assert!(missing(objects.get(id).await));
    assert!(missing(
        PinnedObjects::new(&objects, Some(objects.pin()))
            .get(id)
            .await
    ));
    assert_eq!(pinned.get(id).await.unwrap().canonical_bytes, expected);
    assert_eq!(pinned.exists_many(&[id]).await.unwrap(), [true]);
    drop(pinned);
    assert_eq!(count_files(&retired), 0);
}

fn disk_file_bytes(directory: &Path) -> u64 {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                disk_file_bytes(&entry.path())
            } else {
                metadata.len()
            }
        })
        .sum()
}

#[tokio::test]
async fn a_sweep_retires_loose_objects_and_keeps_the_pools_content() {
    let (dir, objects, first, second) = loose_pool().await;
    let retired = dir.path().join("storage/retired");
    let loose = dir.path().join("storage/loose-objects");
    let loose_before = count_files(&loose);
    let pin = objects.pin();

    let collection = collect(&objects, &[second]).await.unwrap();
    assert!(collection.sweep.loose_objects_retired >= 2);
    assert!(collection.sweep.loose_object_bytes_retired > 0);
    assert_eq!(
        count_files(&loose),
        loose_before - collection.sweep.loose_objects_retired as usize
    );
    assert_eq!(
        count_files(&retired),
        collection.sweep.loose_objects_retired as usize
    );
    assert!(missing(objects.get(ObjectId::from(first)).await));
    let pinned = PinnedObjects::new(&objects, Some(pin));
    pinned.get(ObjectId::from(first)).await.unwrap();
    let content = objects.content_store();
    RepositoryReader::new(&objects, &content)
        .validate_envelope(second)
        .await
        .unwrap();

    drop(pinned);
    assert_eq!(count_files(&retired), 0);
    let report = analyze_structure(&objects, &objects, &[second], SnapshotLimits::default())
        .await
        .unwrap();
    assert_eq!(report.total_unreachable().records, 0);
    assert_eq!(
        report.total_reachable().records,
        collection.marked,
        "every marked object is still there"
    );
}

#[tokio::test]
async fn a_collection_fails_closed() {
    let (dir, objects, first, second) = pool().await;
    let content = ContentStore::new(dir.path().join("content"));
    let store = wheat_store::NetworkStore::new(
        objects.clone(),
        wheat_store::SeparateRepositoryStore::new(objects.clone(), content.clone()),
    );
    assert!(matches!(
        collect(&store, &[]).await,
        Err(StructureCollectionError::NoHeads)
    ));
    let absent = RepositoryEnvelopeId::from_digest([7; 32]);
    assert!(matches!(
        collect(&store, &[second, absent]).await,
        Err(StructureCollectionError::Invalid { head, .. }) if head == absent
    ));
    // A store whose content is not the repository's cannot validate a head that
    // names content.
    assert!(matches!(
        collect(&objects, &[second]).await,
        Err(StructureCollectionError::Invalid { head, .. }) if head == second
    ));
    // A store that cannot collect is refused before anything is read.
    let separate = wheat_store::SeparateRepositoryStore::new(objects.clone(), content.clone());
    assert!(separate.collectable_structure().is_none());
    assert!(matches!(
        collect(&separate, &[second]).await,
        Err(StructureCollectionError::Unsupported)
    ));
    objects.get(ObjectId::from(first)).await.unwrap();
}
/// A store pairing the pool with the content the repository's publishes went to.
fn network_store(
    dir: &tempfile::TempDir,
    objects: &PackedObjectStore,
) -> wheat_store::NetworkStore<
    PackedObjectStore,
    wheat_store::SeparateRepositoryStore<PackedObjectStore>,
> {
    let content = ContentStore::new(dir.path().join("content"));
    wheat_store::NetworkStore::new(
        objects.clone(),
        wheat_store::SeparateRepositoryStore::new(objects.clone(), content),
    )
}

#[tokio::test]
async fn a_head_that_moved_after_validation_is_validated_for_what_it_gained() {
    let (dir, objects, first, second) = pool().await;
    let store = network_store(&dir, &objects);
    let validated = validate_heads(&store, PoolHeads::from([(1, first)]))
        .await
        .unwrap();
    assert_eq!(validated.validated(), 1);

    let collection = collect_structure(
        &store,
        &validated,
        &PoolHeads::from([(1, second)]),
        SnapshotLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!((collection.extended, collection.revalidated), (1, 0));
    assert!(missing(objects.get(ObjectId::from(first)).await));
    objects.get(ObjectId::from(second)).await.unwrap();
}

#[tokio::test]
async fn a_head_validation_did_not_see_or_that_went_back_is_validated_whole() {
    let (dir, objects, first, second) = pool().await;
    let store = network_store(&dir, &objects);
    let validated = validate_heads(&store, PoolHeads::from([(1, second)]))
        .await
        .unwrap();

    // Repository 1 went back to its first publish, which does not extend the second,
    // and repository 2 is new; both are validated whole, each envelope once.
    let collection = collect_structure(
        &store,
        &validated,
        &PoolHeads::from([(1, first), (2, second), (3, first)]),
        SnapshotLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!((collection.extended, collection.revalidated), (0, 1));
    assert_eq!(collection.sweep.objects_dropped, 0, "both heads are kept");
    objects.get(ObjectId::from(first)).await.unwrap();
}

#[tokio::test]
async fn a_head_that_does_not_validate_under_the_hold_removes_nothing() {
    let (dir, objects, first, second) = pool().await;
    let store = network_store(&dir, &objects);
    let validated = validate_heads(&store, PoolHeads::from([(1, second)]))
        .await
        .unwrap();
    let absent = RepositoryEnvelopeId::from_digest([7; 32]);

    assert!(matches!(
        collect_structure(
            &store,
            &validated,
            &PoolHeads::from([(1, absent)]),
            SnapshotLimits::default(),
        )
        .await,
        Err(StructureCollectionError::Invalid { head, .. }) if head == absent
    ));
    assert!(matches!(
        collect_structure(
            &store,
            &validated,
            &PoolHeads::new(),
            SnapshotLimits::default()
        )
        .await,
        Err(StructureCollectionError::NoHeads)
    ));
    objects.get(ObjectId::from(first)).await.unwrap();
}

/// A process that stops while a pin holds what a sweep removed leaves the files
/// behind; opening the store removes them.
#[tokio::test]
async fn opening_removes_what_a_sweep_left_behind() {
    for loose in [false, true] {
        let (dir, objects, first, second) = if loose {
            loose_pool().await
        } else {
            pool().await
        };
        let content = if loose {
            objects.content_store()
        } else {
            ContentStore::new(dir.path().join("content"))
        };
        let store = wheat_store::NetworkStore::new(
            objects.clone(),
            wheat_store::SeparateRepositoryStore::new(objects.clone(), content.clone()),
        );
        let pin = objects.pin();
        let collection = collect(&store, &[second]).await.unwrap();
        drop((store, content));
        objects.close().unwrap();
        let segments = dir.path().join("storage/packed/segments");
        let retired = dir.path().join("storage/retired");
        assert_eq!(
            files_in(&segments).len() as u64,
            collection.sweep.segments_before + collection.sweep.segments_after,
            "loose: {loose}"
        );
        assert_eq!(
            count_files(&retired) as u64,
            collection.sweep.loose_objects_retired
        );

        let objects = PackedObjectStore::open(dir.path().join("storage")).unwrap();
        assert_eq!(
            files_in(&segments).len() as u64,
            collection.sweep.segments_after,
            "loose: {loose}"
        );
        assert!(!retired.exists());
        assert!(missing(objects.get(ObjectId::from(first)).await));
        objects.get(ObjectId::from(second)).await.unwrap();
        drop(pin);
    }
}
