//! Creating and deleting a repository directory as a server serves it.

use std::{fs, path::Path};

use wheat_store::{
    LocalPublicationStore, PackedObjectStore, PublicationStore, RepositoryDirectory,
    RepositoryDirectoryError, RepositoryReader,
};

pub(crate) const LOCATOR: &str = "packed/catalog-locator.sqlite3";

/// Inspect only the installed main database, without creating sidecars or reading
/// uncheckpointed WAL frames. Call this before any ordinary open can fix up the copy.
pub(crate) fn installed_locator(storage: &Path) -> rusqlite::Connection {
    let path = storage.join(LOCATOR);
    assert!(
        path.is_file(),
        "locator was not installed: {}",
        path.display()
    );
    let uri = format!(
        "file:{}?immutable=1",
        path.to_str()
            .unwrap()
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23")
    );
    let db = rusqlite::Connection::open_with_flags(
        uri,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap();
    assert_eq!(
        db.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    let (declared, actual, unsettled): (i64, i64, i64) = db
        .query_row(
            "SELECT locator_count, (SELECT count(*) FROM locator),
             (SELECT count(*) FROM loose_file WHERE pending != 0) FROM checkpoint",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert!(actual > 0, "installed locator has no packed rows");
    assert_eq!(declared, actual);
    assert_eq!(unsettled, 0);
    db
}

/// The names in `parent` other than `keep`, sorted.
fn leftovers(parent: &Path, keep: &[&str]) -> Vec<String> {
    let mut names = fs::read_dir(parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !keep.contains(&name.as_str()) && !name.ends_with(".wheat.lock"))
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[tokio::test]
async fn an_empty_repository_has_its_label_on_the_base_view() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));

    let head = directory.create_empty("main").await.unwrap();

    assert_eq!(head.generation, 0);
    assert_eq!(
        LocalPublicationStore::new(directory.head()).read().unwrap(),
        head
    );
    let objects = directory.open_store().unwrap();
    let content = objects.content_store();
    let reader = RepositoryReader::new(&objects, &content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
    assert_eq!(labels.labels.keys().collect::<Vec<_>>(), ["main"]);
    // Only the repository and its name's lock are left beside it.
    assert_eq!(leftovers(parent.path(), &["repo"]), Vec::<String>::new());
}

#[tokio::test]
async fn creating_over_an_existing_directory_fails_and_leaves_it() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("repo");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("keep"), b"keep").unwrap();

    let error = RepositoryDirectory::new(&root)
        .create_empty("main")
        .await
        .unwrap_err();

    assert!(matches!(error, RepositoryDirectoryError::Exists(path) if path == root));
    assert_eq!(fs::read(root.join("keep")).unwrap(), b"keep");
    assert_eq!(leftovers(parent.path(), &["repo"]), Vec::<String>::new());
}

#[tokio::test]
async fn an_invalid_label_creates_nothing() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));

    let error = directory.create_empty("").await.unwrap_err();

    assert!(matches!(error, RepositoryDirectoryError::Label(_)));
    assert_eq!(leftovers(parent.path(), &[]), Vec::<String>::new());
}

#[test]
fn a_dropped_stage_is_removed_and_nothing_is_installed() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));

    let pending = directory.begin_create().unwrap();
    let stage = pending.directory().root().to_path_buf();
    assert!(stage.is_dir());
    drop(pending);

    assert!(!stage.exists());
    assert!(!directory.root().exists());
}

#[test]
fn a_second_create_of_one_name_is_refused_while_the_first_runs() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));

    let _first = directory.begin_create().unwrap();

    assert!(matches!(
        directory.begin_create().unwrap_err(),
        RepositoryDirectoryError::Locked(_)
    ));
    assert!(matches!(
        directory.delete().unwrap_err(),
        RepositoryDirectoryError::Locked(_)
    ));
}

#[tokio::test]
async fn an_open_repository_is_not_deleted() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));
    directory.create_empty("main").await.unwrap();

    let store = directory.open_store().unwrap();
    let error = directory.delete().unwrap_err();

    assert!(matches!(error, RepositoryDirectoryError::InUse(_)));
    assert!(directory.head().is_file());
    store.close().unwrap();

    directory.delete().unwrap();
    assert!(!directory.root().exists());
    assert_eq!(leftovers(parent.path(), &[]), Vec::<String>::new());
}

#[tokio::test]
async fn a_deleted_name_can_be_created_again() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));
    let first = directory.create_empty("main").await.unwrap();
    directory.delete().unwrap();

    let second = directory.create_empty("trunk").await.unwrap();

    // The same empty repository under another label is another envelope.
    assert_ne!(first.envelope, second.envelope);
    assert_eq!(directory.publications().read().unwrap(), second);
}

#[test]
fn deleting_what_is_missing_or_not_a_repository_fails() {
    let parent = tempfile::tempdir().unwrap();
    let missing = RepositoryDirectory::new(parent.path().join("missing"));
    assert!(matches!(
        missing.delete().unwrap_err(),
        RepositoryDirectoryError::Missing(_)
    ));

    let other = parent.path().join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("repository.head"), b"not really").unwrap();
    assert!(matches!(
        RepositoryDirectory::new(&other).delete().unwrap_err(),
        RepositoryDirectoryError::NotARepository(_)
    ));
    assert!(other.join("repository.head").is_file());
}

#[tokio::test]
async fn what_a_crash_left_is_swept_and_nothing_else() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));
    // A crashed create's stage and a crashed delete's tombstone, both marked.
    for crashed in [
        ".repo.wheat-stage-crashed.tmp",
        ".repo.wheat-deleted-crashed.tmp",
    ] {
        let path = parent.path().join(crashed);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("stage.marker"), b"wheat-repository-stage-v1\n").unwrap();
    }
    // Same shape, but unmarked, wrongly marked, or another name's.
    let unmarked = parent.path().join(".repo.wheat-stage-unmarked.tmp");
    fs::create_dir(&unmarked).unwrap();
    let wrong = parent.path().join(".repo.wheat-stage-wrong.tmp");
    fs::create_dir(&wrong).unwrap();
    fs::write(wrong.join("stage.marker"), b"something else\n").unwrap();
    let other = parent.path().join(".other.wheat-stage-crashed.tmp");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("stage.marker"), b"wheat-repository-stage-v1\n").unwrap();

    directory.create_empty("main").await.unwrap();

    assert_eq!(
        leftovers(parent.path(), &["repo"]),
        [
            ".other.wheat-stage-crashed.tmp",
            ".repo.wheat-stage-unmarked.tmp",
            ".repo.wheat-stage-wrong.tmp",
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_marker_reached_through_a_symlink_is_not_swept() {
    let parent = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    fs::write(
        target.path().join("stage.marker"),
        b"wheat-repository-stage-v1\n",
    )
    .unwrap();
    let linked = parent.path().join(".repo.wheat-stage-linked.tmp");
    std::os::unix::fs::symlink(target.path(), &linked).unwrap();
    let marker_link = parent.path().join(".repo.wheat-stage-marker.tmp");
    fs::create_dir(&marker_link).unwrap();
    std::os::unix::fs::symlink(
        target.path().join("stage.marker"),
        marker_link.join("stage.marker"),
    )
    .unwrap();

    drop(
        RepositoryDirectory::new(parent.path().join("repo"))
            .begin_create()
            .unwrap(),
    );

    assert!(target.path().join("stage.marker").is_file());
    assert!(linked.exists());
    assert!(marker_link.is_dir());
}
#[tokio::test]
async fn a_copy_of_an_open_repository_has_its_head_and_content() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));
    let head = directory.create_empty("main").await.unwrap();
    // Finalizing a deferred writer really seals its bulk segment. The ordinary
    // ImmutableObjectStore::seal hook is a no-op for today's packed store.
    let writer = PackedObjectStore::open_deferred(directory.storage()).unwrap();
    let small = writer.content_store().put(b"hello wheat").unwrap();
    writer.close().unwrap();
    // Keep the source open as a server would; mix new active and loose records
    // with the already sealed record.
    let objects = directory.open_store().unwrap();
    let content = objects.content_store();
    let large = content.put(&vec![7_u8; 3 << 20]).unwrap();
    let active = content.put(b"written after sealing").unwrap();

    let files = directory.files().unwrap();
    let paths = files
        .iter()
        .map(|file| file.path.to_str().unwrap())
        .collect::<Vec<_>>();
    assert!(paths.contains(&"repository.head"), "{paths:?}");
    for left_out in ["lock", "sqlite3", "marker"] {
        assert!(
            !paths.iter().any(|path| path.contains(left_out)),
            "{left_out} in {paths:?}"
        );
    }
    assert!(files.iter().any(|file| file.immutable), "{files:?}");
    assert!(files.iter().filter(|file| file.immutable).all(|file| {
        !file.path.ends_with("repository.head")
            && !file.path.ends_with("catalog.head")
            && !file.path.ends_with("active.segment")
    }));

    let source_storage = directory.storage();
    let loose_name = hex::encode(large.as_bytes());
    let loose_relative = Path::new("loose-content")
        .join(&loose_name[..2])
        .join(&loose_name[2..]);
    let sealed = fs::read_dir(source_storage.join("packed/segments"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "segment"))
        .expect("deferred close wrote a sealed segment");
    let sealed = sealed.strip_prefix(&source_storage).unwrap();
    let authority = [
        Path::new("packed/catalog.head"),
        Path::new("packed/active.segment"),
        sealed,
        loose_relative.as_path(),
    ];
    let before = authority.map(|relative| fs::read(source_storage.join(relative)).unwrap());
    for (path, original) in authority.iter().zip(&before) {
        assert!(!original.is_empty(), "fixture has no bytes for {path:?}");
    }

    let copy = RepositoryDirectory::new(parent.path().join("copy"));
    assert_eq!(directory.copy_to(&copy).unwrap(), files);
    for (path, original) in authority.iter().zip(&before) {
        assert_eq!(
            &fs::read(source_storage.join(path)).unwrap(),
            original,
            "copy changed source authority {path:?}"
        );
        assert_eq!(
            &fs::read(copy.storage().join(path)).unwrap(),
            original,
            "copy changed staged authority {path:?}"
        );
    }
    assert!(copy.is_repository());
    assert_eq!(
        LocalPublicationStore::new(copy.head()).read().unwrap(),
        head
    );
    let locator = installed_locator(&copy.storage());
    let sealed = sealed
        .strip_prefix("packed")
        .unwrap()
        .to_str()
        .unwrap()
        .replace('\\', "/");
    for (id, expected) in [(small, sealed.as_str()), (active, "active.segment")] {
        let source: String = locator
            .query_row(
                "SELECT path FROM locator JOIN physical_source ON source_id = id WHERE digest = ?1",
                [id.as_bytes().as_slice()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source, expected, "{id}: incorrect locator source");
    }
    let loose = copy.storage().join(loose_relative);
    assert_eq!(
        locator
            .query_row(
                "SELECT length FROM loose_file WHERE kind = 1 AND digest = ?1 AND pending = 0",
                [large.as_bytes().as_slice()],
                |row| row.get::<_, u64>(0)
            )
            .unwrap(),
        fs::metadata(&loose).unwrap().len(),
    );
    drop(locator);
    let copied = copy.open_store().unwrap();
    let copied_content = copied.content_store();
    assert_eq!(copied_content.get(small).unwrap(), b"hello wheat");
    assert_eq!(
        copied_content.get(active).unwrap(),
        b"written after sealing"
    );
    assert_eq!(copied_content.get(large).unwrap().len(), 3 << 20);
    let reader = RepositoryReader::new(&copied, &copied_content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
    assert_eq!(labels.labels.keys().collect::<Vec<_>>(), ["main"]);
    assert_eq!(
        leftovers(parent.path(), &["repo", "copy"]),
        Vec::<String>::new()
    );

    // A copy is never made over a directory.
    assert!(matches!(
        directory.copy_to(&copy),
        Err(RepositoryDirectoryError::Exists(_))
    ));
}

#[tokio::test]
async fn a_copy_never_opened_can_be_deleted() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));
    directory.create_empty("main").await.unwrap();
    let copy = RepositoryDirectory::new(parent.path().join("copy"));
    directory.copy_to(&copy).unwrap();

    copy.delete().unwrap();

    assert!(!copy.root().exists());
}

#[test]
fn installing_a_stage_does_not_replace_a_directory_that_appeared_after_begin() {
    let parent = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(parent.path().join("repo"));
    let mut pending = directory.begin_create().unwrap();
    // Renaming onto an empty directory would succeed without no-replace.
    std::fs::create_dir(directory.root()).unwrap();
    let error = pending.install().unwrap_err();
    assert!(matches!(error, RepositoryDirectoryError::Exists(path) if path == directory.root()));
    assert!(pending.directory().root().is_dir());
    assert!(directory.root().read_dir().unwrap().next().is_none());
}
#[cfg(unix)]
#[test]
fn begin_create_refuses_a_symlinked_parent_component() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir(outside.path().join("nested")).unwrap();
    symlink(outside.path(), root.path().join("link")).unwrap();
    let repo = RepositoryDirectory::new(root.path().join("link/nested/repo"));
    assert!(repo.begin_create().is_err());
    assert_eq!(
        fs::read_dir(outside.path().join("nested")).unwrap().count(),
        0
    );
}

#[cfg(unix)]
#[test]
fn drop_cleans_only_the_stage_under_the_held_parent() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("parent");
    let moved = root.path().join("moved");
    let outside = root.path().join("outside");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&outside).unwrap();
    let pending = RepositoryDirectory::new(parent.join("repo"))
        .begin_create()
        .unwrap();
    let stage_name = pending.directory().root().file_name().unwrap().to_owned();
    fs::rename(&parent, &moved).unwrap();
    fs::create_dir(outside.join(&stage_name)).unwrap();
    symlink(&outside, &parent).unwrap();
    drop(pending);
    assert!(outside.join(&stage_name).is_dir());
    assert!(!moved.join(&stage_name).exists());
}

#[cfg(unix)]
#[test]
fn install_and_durability_use_the_same_parents_as_staging() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("parent");
    let moved = root.path().join("moved");
    let outside = root.path().join("outside");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&outside).unwrap();
    let mut pending = RepositoryDirectory::new(parent.join("repo"))
        .begin_create()
        .unwrap();
    let stage_name = pending.directory().root().file_name().unwrap().to_owned();
    fs::rename(&parent, &moved).unwrap();
    fs::create_dir(outside.join(&stage_name)).unwrap();
    symlink(&outside, &parent).unwrap();
    pending.install().unwrap();
    pending.sync_parent().unwrap();
    assert!(outside.join(&stage_name).is_dir());
    assert!(!outside.join("repo").exists());
    assert!(moved.join("repo/stage.marker").is_file());
}
#[cfg(unix)]
#[test]
fn anchored_cleanup_refuses_replacements_and_preserves_an_overdeep_stage() {
    use std::{ffi::OsStr, fs::File};
    use wheat_store::remove_staged_directory;

    let root = tempfile::tempdir().unwrap();
    let held_parent = File::open(root.path()).unwrap();
    let name = OsStr::new("stage");
    let stage = root.path().join(name);
    fs::create_dir(&stage).unwrap();
    let held_stage = File::open(&stage).unwrap();
    let moved = root.path().join("moved");
    fs::rename(&stage, &moved).unwrap();
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join("sentinel"), b"replacement").unwrap();
    assert!(remove_staged_directory(&held_parent, name, &held_stage).is_err());
    assert_eq!(fs::read(stage.join("sentinel")).unwrap(), b"replacement");

    let mut overdeep = moved.clone();
    for _ in 0..17 {
        overdeep.push("d");
    }
    fs::create_dir_all(&overdeep).unwrap();
    fs::write(moved.join("marker"), b"private stage").unwrap();
    let error =
        remove_staged_directory(&held_parent, OsStr::new("moved"), &held_stage).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(overdeep.is_dir());
    assert_eq!(fs::read(moved.join("marker")).unwrap(), b"private stage");
    fs::remove_dir(overdeep).unwrap();
    remove_staged_directory(&held_parent, OsStr::new("moved"), &held_stage).unwrap();
    assert!(!moved.exists());
}
