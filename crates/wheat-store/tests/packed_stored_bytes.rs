//! A packed store keeps what its files take on disk as they come and go, so asking
//! for its size lists no directory.

use std::{fs, path::Path};

use wheat_core::*;
use wheat_store::*;

/// Files in the published tree, each one directory entry.
const WIDTH: usize = 48;
/// Objects and content over this many bytes are written loose.
const LOOSE_THRESHOLD: usize = 256;

fn small_content(index: usize) -> Vec<u8> {
    format!("small {index}").into_bytes()
}

/// A tree whose root directory is too wide for a segment.
fn wide_tree() -> Tree {
    (0..WIDTH)
        .map(|index| {
            (
                format!("file{index:02}"),
                FileValue {
                    content: ContentId::of(&small_content(index)),
                    kind: FileKind::Regular,
                },
            )
        })
        .collect()
}

/// Publishes a repository with loose objects and loose content in it.
async fn publish(objects: &PackedObjectStore, heads: &LocalPublicationStore) {
    let content = objects.content_store();
    for index in 0..WIDTH {
        content.put(&small_content(index)).unwrap();
    }
    content.put(&vec![b'a'; 4 * LOOSE_THRESHOLD]).unwrap();
    RepositoryPublisher::new(objects, &content, heads)
        .initialize(&Repository::new(wide_tree()))
        .await
        .unwrap();
}

/// The bytes of every file under `path`.
fn file_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .map(|entry| entry.unwrap())
        .map(|entry| {
            if entry.file_type().unwrap().is_dir() {
                file_bytes(&entry.path())
            } else {
                entry.metadata().unwrap().len()
            }
        })
        .sum()
}

/// What the store's files take, measured by listing them. The record of the last
/// content check is not the store's state, and a repack writes one only when it took
/// long enough for its files' times to be settled.
fn listed(storage: &Path) -> StoredBytes {
    let packed = storage.join("packed");
    let generations = storage.join("content-generations");
    let checked = fs::metadata(generations.join("checked")).map_or(0, |file| file.len());
    StoredBytes {
        segments: file_bytes(&packed.join("segments")),
        active_segment: fs::metadata(packed.join("active.segment")).map_or(0, |file| file.len()),
        content_generation: file_bytes(&generations) - checked,
        loose_objects: file_bytes(&storage.join("loose-objects")),
        loose_content: file_bytes(&storage.join("loose-content")),
    }
}

async fn repack(objects: &PackedObjectStore, heads: &LocalPublicationStore) {
    let plan = objects
        .plan_repack(heads, RepackOptions::default())
        .await
        .unwrap();
    objects.execute_repack(heads, plan).unwrap();
}

#[tokio::test]
async fn stored_bytes_follow_writes_reopen_and_repack() {
    let directory = tempfile::tempdir().unwrap();
    let storage = directory.path().join("storage");
    let heads = LocalPublicationStore::new(directory.path().join("repository.head"));
    let objects =
        PackedObjectStore::create_with_loose_threshold(&storage, LOOSE_THRESHOLD).unwrap();
    assert_eq!(objects.stored_bytes().unwrap(), listed(&storage));

    publish(&objects, &heads).await;
    let written = objects.stored_bytes().unwrap();
    assert!(written.loose_objects > 0, "{written:?}");
    assert!(written.loose_content > 0, "{written:?}");
    assert_eq!(written, listed(&storage));
    drop(objects);

    let reopened = PackedObjectStore::open_with_loose_threshold(&storage, LOOSE_THRESHOLD).unwrap();
    assert_eq!(reopened.stored_bytes().unwrap(), written);

    repack(&reopened, &heads).await;
    let repacked = reopened.stored_bytes().unwrap();
    assert_eq!(repacked.loose_objects, 0, "{repacked:?}");
    assert_eq!(repacked.loose_content, 0, "{repacked:?}");
    assert!(repacked.content_generation > 0, "{repacked:?}");
    assert_eq!(repacked, listed(&storage));
    assert_eq!(
        repacked.total(),
        repacked.segments
            + repacked.active_segment
            + repacked.content_generation
            + repacked.loose_objects
            + repacked.loose_content
    );
    drop(reopened);

    let reopened = PackedObjectStore::open_with_loose_threshold(&storage, LOOSE_THRESHOLD).unwrap();
    assert_eq!(reopened.stored_bytes().unwrap(), repacked);
}

/// A stock index is rebuilt. A strict locator may hold the only record of a
/// pending loose mutation, so its loss cannot authorize relisting or cleanup.
#[tokio::test]
async fn a_lost_locator_obeys_the_platform_recovery_policy() {
    let directory = tempfile::tempdir().unwrap();
    let storage = directory.path().join("storage");
    let heads = LocalPublicationStore::new(directory.path().join("repository.head"));
    let objects =
        PackedObjectStore::create_with_loose_threshold(&storage, LOOSE_THRESHOLD).unwrap();
    publish(&objects, &heads).await;
    #[cfg(not(target_os = "macos"))]
    let written = objects.stored_bytes().unwrap();
    objects.close().unwrap();

    for name in [
        "catalog-locator.sqlite3",
        "catalog-locator.sqlite3-wal",
        "catalog-locator.sqlite3-shm",
    ] {
        let path = storage.join("packed").join(name);
        if path.exists() {
            fs::remove_file(path).unwrap();
        }
    }
    let shard = fs::read_dir(storage.join("loose-content"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let prefix = shard.file_name().unwrap().to_str().unwrap();
    // Mirror the current content writer's digest-shard and UUID format.
    let leftover = shard.join(format!(
        ".{prefix}{}.00112233445546778899aabbccddeeff.tmp",
        "ab".repeat(31)
    ));
    fs::write(&leftover, b"a crashed content write").unwrap();
    let unknown = shard.join(format!(".{prefix}{}.4242.0.tmp", "ab".repeat(31)));
    fs::write(&unknown, b"not a content temporary").unwrap();

    let reopened = PackedObjectStore::open_with_loose_threshold(&storage, LOOSE_THRESHOLD);
    #[cfg(target_os = "macos")]
    {
        assert!(matches!(
            reopened,
            Err(wheat_store::ObjectStoreError::Integrity(ref detail))
                if detail.contains("established locator database missing")
        ));
        assert!(!storage.join("packed/catalog-locator.sqlite3").exists());
        assert_eq!(fs::read(&leftover).unwrap(), b"a crashed content write");
    }
    #[cfg(not(target_os = "macos"))]
    {
        let reopened = reopened.unwrap();
        assert!(!leftover.exists());
        assert_eq!(reopened.stored_bytes().unwrap(), written);
    }
    assert_eq!(fs::read(&unknown).unwrap(), b"not a content temporary");
}
