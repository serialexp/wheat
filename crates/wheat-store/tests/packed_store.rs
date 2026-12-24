use wheat_core::{ContentId, DirectoryEntry, DirectoryNode, FileKind, FileValue, ObjectId};
use wheat_store::{ContentStoreError, ImmutableObjectStore, PackedObjectStore};

#[tokio::test]
async fn metadata_and_content_share_segments_without_namespace_confusion() {
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("storage");
    let bytes = DirectoryNode::default().canonical_bytes();
    let id = ObjectId::of_canonical_bytes(&bytes);
    let content_id = ContentId::of(&bytes);
    {
        let objects = PackedObjectStore::create(&storage).unwrap();
        let content = objects.content_store();
        objects.put_batch(&[(id, bytes.clone())], 1).await.unwrap();
        content.put(&bytes).unwrap();
        assert_eq!(objects.get(id).await.unwrap().canonical_bytes, bytes);
        assert_eq!(content.get(content_id).unwrap(), bytes);
    }
    let objects = PackedObjectStore::open(&storage).unwrap();
    assert_eq!(objects.get(id).await.unwrap().canonical_bytes, bytes);
    assert_eq!(objects.content_store().get(content_id).unwrap(), bytes);
    assert!(!storage.join("loose-content").exists());
    assert_eq!(
        std::fs::read_dir(storage.join("packed/segments"))
            .unwrap()
            .count(),
        0
    );
    assert!(storage.join("packed/active.segment").is_file());
}

#[test]
fn close_requires_exclusive_ownership_and_releases_the_catalog_lock() {
    let root = tempfile::tempdir().unwrap();
    let objects = PackedObjectStore::open_deferred(root.path()).unwrap();
    let content = objects.content_store();
    let error = objects.close().unwrap_err();
    assert!(error.to_string().contains("StillReferenced"));
    drop(content);

    let objects = PackedObjectStore::open_deferred(root.path()).unwrap();
    objects.close().unwrap();
    PackedObjectStore::open(root.path())
        .unwrap()
        .close()
        .unwrap();
}

#[tokio::test]
async fn deferred_batches_share_one_pack_and_reopen_after_consuming_close() {
    let root = tempfile::tempdir().unwrap();
    let objects = PackedObjectStore::open_deferred(root.path()).unwrap();
    let mut expected = Vec::new();
    for index in 0_u64..128 {
        let bytes = DirectoryNode::new([(
            format!("file-{index}"),
            DirectoryEntry::File(FileValue {
                content: ContentId::of(&index.to_be_bytes()),
                kind: FileKind::Regular,
            }),
        )])
        .unwrap()
        .canonical_bytes();
        let id = ObjectId::of_canonical_bytes(&bytes);
        objects.put_batch(&[(id, bytes.clone())], 1).await.unwrap();
        assert_eq!(objects.get(id).await.unwrap().canonical_bytes, bytes);
        expected.push((id, bytes));
    }
    objects.close().unwrap();

    assert_eq!(
        std::fs::read_dir(root.path().join("packed/segments"))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        std::fs::read_dir(root.path().join("packed/catalog"))
            .unwrap()
            .count(),
        1
    );
    let reopened = PackedObjectStore::open(root.path()).unwrap();
    for (id, bytes) in expected {
        assert_eq!(reopened.get(id).await.unwrap().canonical_bytes, bytes);
    }
}

#[test]
fn large_content_uses_standalone_fallback() {
    let root = tempfile::tempdir().unwrap();
    let objects =
        PackedObjectStore::create_with_loose_threshold(root.path().join("storage"), 16).unwrap();
    let content = objects.content_store();
    let id = content.put(&[9; 17]).unwrap();
    assert!(content.path(id).is_file());
    assert_eq!(content.get(id).unwrap(), [9; 17]);
}

#[test]
fn bounded_content_reads_cover_active_packed_and_loose_backends() {
    for threshold in [usize::MAX, 0] {
        let root = tempfile::tempdir().unwrap();
        let objects =
            PackedObjectStore::create_with_loose_threshold(root.path().join("storage"), threshold)
                .unwrap();
        let content = objects.content_store();
        let bytes = vec![11; 4096];
        let id = content.put(&bytes).unwrap();

        assert!(matches!(
            content.get_bounded(id, bytes.len() - 1),
            Err(ContentStoreError::TooLarge { id: actual, max, minimum })
                if actual == id && max == bytes.len() - 1 && minimum == bytes.len()
        ));
        assert_eq!(content.get_bounded(id, bytes.len()).unwrap(), bytes);
    }
}

#[test]
fn bounded_content_reads_cover_sealed_packs() {
    let root = tempfile::tempdir().unwrap();
    let bytes = vec![12; 4096];
    let id;
    {
        let objects = PackedObjectStore::open_deferred(root.path()).unwrap();
        let content = objects.content_store();
        id = content.put(&bytes).unwrap();
        drop(content);
        objects.close().unwrap();
    }
    let objects = PackedObjectStore::open(root.path()).unwrap();
    let content = objects.content_store();

    assert!(matches!(
        content.get_bounded(id, bytes.len() - 1),
        Err(ContentStoreError::TooLarge { id: actual, minimum, .. })
            if actual == id && minimum == bytes.len()
    ));
    assert_eq!(content.get_bounded(id, bytes.len()).unwrap(), bytes);
}

/// Content lengths come back from every place packed content can live (the pending bulk
/// tail, a sealed segment, the active segment and a loose fallback) without a payload
/// read, which the trace's content read counter shows.
#[test]
fn logical_length_covers_every_packed_location_without_reading_payloads() {
    let root = tempfile::tempdir().unwrap();
    let small = vec![13; 4096];
    let (objects, trace) = PackedObjectStore::open_deferred_traced(root.path()).unwrap();
    let content = objects.content_store();
    let id = content.put(&small).unwrap();
    // Before close the record sits in the unpublished bulk segment.
    assert_eq!(content.logical_length(id).unwrap(), 4096);
    assert_eq!(trace.snapshot().unwrap().content_gets, 0);
    // A read does count, so the zero above is not a counter that never moves.
    assert_eq!(content.get(id).unwrap(), small);
    let read = trace.snapshot().unwrap();
    assert_eq!(read.content_gets, 1);
    assert_eq!(read.content_get_bytes, 4096);
    drop(content);
    objects.close().unwrap();

    let objects = PackedObjectStore::open(root.path()).unwrap();
    let content = objects.content_store();
    // Sealed by close.
    assert_eq!(content.logical_length(id).unwrap(), 4096);
    // Active segment.
    let active = content.put(&[14; 100]).unwrap();
    assert_eq!(content.logical_length(active).unwrap(), 100);
    let empty = content.put(b"").unwrap();
    assert_eq!(content.logical_length(empty).unwrap(), 0);
    let missing = ContentId::of(b"never stored");
    assert!(matches!(
        content.logical_length(missing),
        Err(ContentStoreError::Missing(actual)) if actual == missing
    ));

    // Loose fallback for content over the threshold.
    let loose_root = tempfile::tempdir().unwrap();
    let objects =
        PackedObjectStore::create_with_loose_threshold(loose_root.path().join("storage"), 16)
            .unwrap();
    let content = objects.content_store();
    let loose = content.put(&[15; 17]).unwrap();
    assert!(content.path(loose).is_file());
    assert_eq!(content.logical_length(loose).unwrap(), 17);
}

/// A content read is authenticated once, wherever packed content lives: the pending bulk
/// tail, a sealed segment, the active segment or a loose fallback.
#[test]
fn a_packed_content_read_hashes_its_bytes_once() {
    let hashed_by_get = |content: &wheat_store::ContentStore, id: ContentId| {
        let before = wheat_core::content_bytes_hashed();
        let bytes = content.get(id).unwrap();
        (
            wheat_core::content_bytes_hashed() - before,
            bytes.len() as u64,
        )
    };
    let root = tempfile::tempdir().unwrap();
    let objects = PackedObjectStore::open_deferred(root.path()).unwrap();
    let content = objects.content_store();
    let pending = content.put(&[21; 4096]).unwrap();
    let (hashed, length) = hashed_by_get(&content, pending);
    assert_eq!(hashed, length, "bulk tail");
    drop(content);
    objects.close().unwrap();

    let objects = PackedObjectStore::open(root.path()).unwrap();
    let content = objects.content_store();
    let (hashed, length) = hashed_by_get(&content, pending);
    assert_eq!(hashed, length, "sealed segment");
    let active = content.put(&[22; 4096]).unwrap();
    let (hashed, length) = hashed_by_get(&content, active);
    assert_eq!(hashed, length, "active segment");

    let loose_root = tempfile::tempdir().unwrap();
    let objects =
        PackedObjectStore::create_with_loose_threshold(loose_root.path().join("storage"), 16)
            .unwrap();
    let content = objects.content_store();
    let loose = content.put(&[23; 4096]).unwrap();
    let (hashed, length) = hashed_by_get(&content, loose);
    assert_eq!(hashed, length, "loose fallback");
}

#[tokio::test]
async fn large_metadata_uses_standalone_fallback() {
    let root = tempfile::tempdir().unwrap();
    let objects =
        PackedObjectStore::create_with_loose_threshold(root.path().join("storage"), 1).unwrap();
    let bytes = DirectoryNode::default().canonical_bytes();
    let id = ObjectId::of_canonical_bytes(&bytes);

    objects.put_if_absent(id, &bytes).await.unwrap();

    assert_eq!(objects.get(id).await.unwrap().canonical_bytes, bytes);
}

/// Opening removes what crashed writes left behind: temporary files in the catalog root
/// and `segments`, an unrenamed next active segment, and content generations staged
/// without an index. Anything not provably Wheat's own stays.
#[tokio::test]
async fn open_removes_crashed_writes_leftovers_and_nothing_else() {
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("storage");
    let bytes = DirectoryNode::default().canonical_bytes();
    let id = ObjectId::of_canonical_bytes(&bytes);
    {
        let objects = PackedObjectStore::create(&storage).unwrap();
        objects.put_batch(&[(id, bytes.clone())], 1).await.unwrap();
    }
    let packed = storage.join("packed");
    let generations = storage.join("content-generations");
    let write = |path: std::path::PathBuf| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"leftover").unwrap();
        path
    };
    let leftovers = [
        write(packed.join(".tmpA1b2C3")),
        write(packed.join("segments/.tmpZz9Yy8")),
        write(packed.join("active.segment.next")),
        write(generations.join("7/shard-000000.pack")),
        write(generations.join("7/shard-000000.manifest")),
        write(generations.join(format!("7-{}.manifest", "ab".repeat(32)))),
    ];
    let kept = [
        write(packed.join(".tmp-not-ours")),
        write(packed.join("segments/notes.txt")),
        write(generations.join("8/shard-000000.pack")),
        write(generations.join("8/notes.txt")),
        write(generations.join("07/shard-000000.pack")),
    ];

    let objects = PackedObjectStore::open(&storage).unwrap();

    for path in &leftovers {
        assert!(!path.exists(), "{} was left", path.display());
    }
    assert!(!generations.join("7").exists());
    for path in &kept {
        assert!(path.exists(), "{} was removed", path.display());
    }
    assert_eq!(objects.get(id).await.unwrap().canonical_bytes, bytes);
}
