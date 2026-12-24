#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use wheat_git::{
    AtomicImportError, StageImportOptions, StagedImportError, atomic_import, finalize_import,
    finalize_into_network, stage_import,
};
use wheat_store::{LocalPublicationStore, PackedObjectStore, PublicationStore, RepositoryReader};

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn git_status(root: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-b", "main"]);
    std::fs::write(root.path().join("file"), b"one\n").unwrap();
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "-m", "root"]);
    git(root.path(), &["checkout", "-b", "feature"]);
    std::fs::write(root.path().join("feature"), b"feature\n").unwrap();
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "-m", "feature"]);
    git(root.path(), &["checkout", "main"]);
    std::fs::write(root.path().join("file"), b"two\n").unwrap();
    git(root.path(), &["commit", "-am", "main"]);
    root
}

fn repeated_edit_fixture(commits: usize) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-b", "main"]);
    // Keep the long fixture's object layout deterministic across Git versions.
    git(root.path(), &["config", "maintenance.auto", "false"]);
    git(root.path(), &["config", "gc.auto", "0"]);
    let mut content = (0..256)
        .map(|line| format!("line {line:04}: unchanged fixture content\n"))
        .collect::<String>();
    content.replace_range(0..4, "0000");
    std::fs::write(root.path().join("file"), &content).unwrap();
    git(root.path(), &["add", "file"]);
    git(root.path(), &["commit", "-m", "root"]);
    for revision in 1..=commits {
        content.replace_range(0..4, &format!("{revision:04}"));
        std::fs::write(root.path().join("file"), &content).unwrap();
        git(root.path(), &["commit", "-am", "repeated edit"]);
    }
    root
}

fn large_binary_fixture() -> (tempfile::TempDir, Vec<u8>) {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-b", "main"]);
    let mut content = vec![0_u8; 17 * 1024 * 1024];
    for (index, byte) in content.iter_mut().enumerate() {
        *byte = (index.wrapping_mul(31) >> 9) as u8;
    }
    std::fs::write(root.path().join("model.bin"), &content).unwrap();
    git(root.path(), &["add", "model.bin"]);
    git(root.path(), &["commit", "-m", "large binary"]);
    (root, content)
}

fn oversized_binary_fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-b", "main"]);
    let file = std::fs::File::create(root.path().join("too-large.bin")).unwrap();
    file.set_len(64 * 1024 * 1024 + 1).unwrap();
    git(root.path(), &["add", "too-large.bin"]);
    git(root.path(), &["commit", "-m", "oversized binary"]);
    root
}

/// A history that edits files in nested directories, deletes one, turns a file into a
/// directory, a directory into a file, and back.
fn reshaping_fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let write = |path: &str, text: &str| {
        let path = r.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    git(r, &["init", "-b", "main"]);
    write("a/b/c.txt", "c\n");
    write("a/d.txt", "d\n");
    write("x", "x is a file\n");
    write("top.txt", "top\n");
    git(r, &["add", "-A"]);
    git(r, &["commit", "-m", "root"]);

    std::fs::remove_file(r.join("x")).unwrap();
    write("x/y.txt", "x is a directory\n");
    write("a/d.txt", "d, changed\n");
    std::fs::remove_file(r.join("top.txt")).unwrap();
    git(r, &["add", "-A"]);
    git(r, &["commit", "-m", "x becomes a directory"]);

    std::fs::remove_dir_all(r.join("a/b")).unwrap();
    write("a/b", "a/b is a file\n");
    write("x/y.txt", "x is still a directory\n");
    git(r, &["add", "-A"]);
    git(r, &["commit", "-m", "a/b becomes a file"]);

    std::fs::remove_dir_all(r.join("x")).unwrap();
    write("x", "x is a file again\n");
    git(r, &["add", "-A"]);
    git(r, &["commit", "-m", "x becomes a file again"]);
    root
}

fn oid_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
        .collect()
}

/// Staging one commit per call makes every call re-check the mapping of the commit
/// before it: its edits are replayed and every touched path is looked up in both
/// trees. Valid mappings must pass, and the result must match an atomic import.
#[tokio::test]
async fn resuming_one_commit_at_a_time_accepts_every_valid_mapping() {
    let history = reshaping_fixture();
    let root = tempfile::tempdir().unwrap();
    let atomic_head = atomic_import(
        history.path(),
        &root.path().join("atomic"),
        "refs/heads/main",
    )
    .await
    .unwrap();

    let resumable = root.path().join("resumable");
    std::fs::create_dir(&resumable).unwrap();
    let objects = PackedObjectStore::create(resumable.join("storage")).unwrap();
    let content = objects.content_store();
    let journal = resumable.join("import.sqlite");
    let mut calls = 0;
    loop {
        let progress = stage_import(
            history.path(),
            &journal,
            &objects,
            &content,
            Some(1),
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
        calls += 1;
        if progress.complete {
            break;
        }
        assert!(calls < 16, "staging made no progress");
    }
    assert!(calls >= 4, "each of the four commits needs its own call");
    let head = finalize_import(
        history.path(),
        &journal,
        &objects,
        &content,
        &LocalPublicationStore::new(resumable.join("repository.head")),
        "refs/heads/main",
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(head, atomic_head);
}

/// The re-check is what makes resuming safe: a completed mapping pointed at the
/// wrong view is refused, not built upon.
#[tokio::test]
async fn resuming_after_a_tampered_mapping_is_refused() {
    let history = reshaping_fixture();
    let root = tempfile::tempdir().unwrap();
    let objects = PackedObjectStore::create(root.path().join("storage")).unwrap();
    let content = objects.content_store();
    let journal = root.path().join("import.sqlite");
    let mut calls = 0;
    loop {
        let progress = stage_import(
            history.path(),
            &journal,
            &objects,
            &content,
            Some(1),
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
        if progress.completed_commits >= 2 {
            break;
        }
        calls += 1;
        assert!(calls < 16, "staging made no progress");
    }

    let first = oid_bytes(&git(history.path(), &["rev-parse", "HEAD~3"]));
    let second = oid_bytes(&git(history.path(), &["rev-parse", "HEAD~2"]));
    let connection = rusqlite::Connection::open(&journal).unwrap();
    let changed = connection
        .execute(
            "UPDATE work SET view_id = (SELECT view_id FROM work WHERE oid = ?1) WHERE oid = ?2",
            [&first, &second],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(connection);

    let result = stage_import(
        history.path(),
        &journal,
        &objects,
        &content,
        Some(1),
        &StageImportOptions::default(),
    )
    .await;
    assert!(
        matches!(result, Err(StagedImportError::InvalidMapping(..))),
        "{result:?}"
    );
}

fn private_stage(root: &Path, destination: &str, id: &str) -> PathBuf {
    root.join(format!(".{destination}.wheat-stage-{id}.tmp"))
}

fn stage_names(root: &Path, destination: &str) -> Vec<String> {
    let prefix = format!(".{destination}.wheat-stage-");
    let mut names = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(&prefix) && name.ends_with(".tmp"))
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[tokio::test]
async fn atomic_and_resumable_imports_publish_the_same_envelope() {
    let git = fixture();
    let root = tempfile::tempdir().unwrap();
    let atomic = root.path().join("atomic");
    let resumable = root.path().join("resumable");

    let atomic_head = atomic_import(git.path(), &atomic, "refs/heads/main")
        .await
        .unwrap();

    std::fs::create_dir(&resumable).unwrap();
    let objects = PackedObjectStore::create(resumable.join("storage")).unwrap();
    let content = objects.content_store();
    let journal = resumable.join("import.sqlite");
    let publications = LocalPublicationStore::new(resumable.join("repository.head"));
    loop {
        let progress = stage_import(
            git.path(),
            &journal,
            &objects,
            &content,
            None,
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
        if progress.complete {
            break;
        }
    }
    let resumable_head = finalize_import(
        git.path(),
        &journal,
        &objects,
        &content,
        &publications,
        "refs/heads/main",
        &StageImportOptions::default(),
    )
    .await
    .unwrap();

    assert_eq!(atomic_head, resumable_head);
    let atomic_objects = PackedObjectStore::open(atomic.join("storage")).unwrap();
    let atomic_content = atomic_objects.content_store();
    let atomic_reader = RepositoryReader::new(&atomic_objects, &atomic_content);
    let atomic_envelope = atomic_reader.envelope(atomic_head.envelope).await.unwrap();
    atomic_reader
        .validate_complete(atomic_envelope.state)
        .await
        .unwrap();
    let labels = atomic_reader
        .view_label_manifest(atomic_envelope.labels)
        .await
        .unwrap();
    assert_eq!(labels.labels.len(), 2);
    assert_eq!(
        labels.labels["main"].original_git_ref.as_deref(),
        Some("refs/heads/main")
    );
    assert_eq!(
        LocalPublicationStore::new(atomic.join("repository.head"))
            .read()
            .unwrap(),
        atomic_head
    );
}

#[tokio::test]
async fn resumable_packed_import_reopens_before_authenticated_publication() {
    let git = fixture();
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("resumable");
    std::fs::create_dir(&repository).unwrap();
    let storage = repository.join("storage");
    let journal = repository.join("import.sqlite");
    let publication_path = repository.join("repository.head");

    {
        let objects = PackedObjectStore::create(&storage).unwrap();
        let content = objects.content_store();
        let progress = stage_import(
            git.path(),
            &journal,
            &objects,
            &content,
            Some(1),
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
        assert!(!progress.complete);
        drop(content);
        objects.close().unwrap();
    }

    {
        let objects = PackedObjectStore::open(&storage).unwrap();
        let content = objects.content_store();
        loop {
            let progress = stage_import(
                git.path(),
                &journal,
                &objects,
                &content,
                None,
                &StageImportOptions::default(),
            )
            .await
            .unwrap();
            if progress.complete {
                break;
            }
        }
        drop(content);
        objects.close().unwrap();
    }

    let head = {
        let objects = PackedObjectStore::open(&storage).unwrap();
        let content = objects.content_store();
        let publications = LocalPublicationStore::new(&publication_path);
        let head = finalize_import(
            git.path(),
            &journal,
            &objects,
            &content,
            &publications,
            "refs/heads/main",
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(publications.read().unwrap(), head);
        drop(content);
        objects.close().unwrap();
        head
    };

    // Publication is trusted only after a fresh packed-store open authenticates
    // the active segment and every object reachable from the published envelope.
    let objects = PackedObjectStore::open(&storage).unwrap();
    let content = objects.content_store();
    let reader = RepositoryReader::new(&objects, &content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    reader.validate_complete(envelope.state).await.unwrap();
    assert_eq!(
        LocalPublicationStore::new(publication_path).read().unwrap(),
        head
    );
}

/// The history was staged durably, but a deferred handle cannot say so: whatever it
/// adds itself is unsynced. The same journal finalizes once a durable handle has it.
#[tokio::test]
async fn an_ordinary_finalizer_publishes_nothing_from_a_deferred_store() {
    use wheat_store::{ContentStore, Durability, ImmutableObjectStore, LooseObjectStore};

    async fn stage<O: ImmutableObjectStore>(
        git: &Path,
        root: &Path,
        objects: &O,
        content: &ContentStore,
    ) {
        let journal = root.join("import.sqlite");
        let options = StageImportOptions::default();
        while !stage_import(git, &journal, objects, content, None, &options)
            .await
            .unwrap()
            .complete
        {}
    }

    async fn refuses<O: ImmutableObjectStore>(
        git: &Path,
        root: &Path,
        objects: &O,
        content: &ContentStore,
    ) {
        let journal = root.join("import.sqlite");
        let heads = LocalPublicationStore::new(root.join("repository.head"));
        let options = StageImportOptions::default();
        let branch = "refs/heads/main";
        let head = finalize_import(git, &journal, objects, content, &heads, branch, &options).await;
        assert!(head.is_err(), "{head:?}");
        assert!(!root.join("repository.head").exists());
        let named = finalize_into_network(git, &journal, objects, content, branch, &options).await;
        assert!(named.is_err(), "{named:?}");
    }

    async fn finalizes<O: ImmutableObjectStore>(
        git: &Path,
        root: &Path,
        objects: &O,
        content: &ContentStore,
    ) {
        let heads = LocalPublicationStore::new(root.join("repository.head"));
        let head = finalize_import(
            git,
            root.join("import.sqlite"),
            objects,
            content,
            &heads,
            "refs/heads/main",
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(heads.read().unwrap(), head);
    }

    let git = fixture();
    let packed = tempfile::tempdir().unwrap();
    let storage = packed.path().join("storage");
    let objects = PackedObjectStore::create(&storage).unwrap();
    stage(
        git.path(),
        packed.path(),
        &objects,
        &objects.content_store(),
    )
    .await;
    objects.close().unwrap();
    let objects = PackedObjectStore::open_deferred(&storage).unwrap();
    refuses(
        git.path(),
        packed.path(),
        &objects,
        &objects.content_store(),
    )
    .await;
    objects.close().unwrap();
    let objects = PackedObjectStore::open(&storage).unwrap();
    finalizes(
        git.path(),
        packed.path(),
        &objects,
        &objects.content_store(),
    )
    .await;
    objects.close().unwrap();

    let loose = tempfile::tempdir().unwrap();
    let path = loose.path().join("objects");
    let content = ContentStore::new(loose.path().join("content"));
    let durable = LooseObjectStore::new(&path);
    stage(git.path(), loose.path(), &durable, &content).await;
    let deferred = LooseObjectStore::with_durability(&path, Durability::Deferred);
    refuses(git.path(), loose.path(), &deferred, &content).await;
    finalizes(git.path(), loose.path(), &durable, &content).await;
}

#[test]
fn private_commit_content_requires_the_held_deferred_store() {
    use wheat_core::{
        ContentId, RepositoryEnvelopeId, VerifiedContent, edit_application::ContentSource,
    };
    use wheat_store::{RepositoryDirectory, RepositoryHead};

    let root = tempfile::tempdir().unwrap();
    let first = RepositoryDirectory::new(root.path().join("first"));
    let second = RepositoryDirectory::new(root.path().join("second"));
    let pending = first.begin_create().unwrap();
    let foreign = second.begin_create().unwrap();
    let storage = pending.verified_directory().unwrap().storage();
    let objects = PackedObjectStore::open_deferred(&storage).unwrap();
    assert!(foreign.verified_commit_content(&objects).is_err());

    let content = VerifiedContent::new(b"provisional content of a whole-file edit".as_slice());
    let store = objects.content_store();
    store.put_verified(content).unwrap();
    let mut source = wheat_store::CommitContentSource::checked(&store);
    assert!(source.confirm(content.id()).is_err());
    let private = pending.verified_commit_content(&objects).unwrap();
    assert!(std::ptr::eq(private.objects(), &objects));
    private.source().confirm(content.id()).unwrap();
    assert!(private.source().is_available(content.id()).unwrap());
    assert!(
        !private
            .source()
            .is_available(ContentId::of(b"absent"))
            .unwrap()
    );
    assert!(!matches!(source.is_available(content.id()), Ok(true)));
    assert!(source.confirm(content.id()).is_err());

    let head = RepositoryHead::initial(RepositoryEnvelopeId::from_digest([7; 32]));
    private.initialize_private_head(head).unwrap();
    assert_eq!(
        LocalPublicationStore::new(pending.directory().head())
            .read()
            .unwrap(),
        head,
    );
    assert!(!foreign.directory().head().exists());
    assert!(!first.head().exists());

    drop(private);
    drop(store);
    objects.close().unwrap();
    let durable = PackedObjectStore::open(storage).unwrap();
    assert!(pending.verified_commit_content(&durable).is_err());
    durable.close().unwrap();
}

#[tokio::test]
async fn traced_atomic_import_reports_bounded_progress_and_ordered_phases() {
    let git = fixture();
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("atomic");
    let mut events = Vec::new();

    wheat_git::atomic_import_with_observer(git.path(), &destination, "refs/heads/main", |event| {
        if matches!(
            event,
            wheat_git::AtomicImportEvent::PhaseStarted {
                phase: wheat_git::AtomicImportPhase::Install,
            }
        ) {
            assert!(!destination.exists(), "private head escaped before install");
        }
        events.push(event)
    })
    .await
    .unwrap();

    let progress = events
        .iter()
        .filter_map(|event| match event {
            wheat_git::AtomicImportEvent::StageProgress { complete, .. } => Some(*complete),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(progress.last(), Some(&true));
    assert!(progress.len() <= 2);
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                wheat_git::AtomicImportEvent::FinalizePhaseStarted { phase } => Some(*phase),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [
            wheat_git::FinalizePhase::Preflight,
            wheat_git::FinalizePhase::JournalAuthenticationAccumulation,
            wheat_git::FinalizePhase::AggregateSetConstruction,
            wheat_git::FinalizePhase::BatchFlush,
            wheat_git::FinalizePhase::PrepareEnvelopeValidation,
            wheat_git::FinalizePhase::HeadInitialize,
        ]
    );
    assert!(matches!(
        events.last(),
        Some(wheat_git::AtomicImportEvent::PhaseFinished {
            phase: wheat_git::AtomicImportPhase::ParentSync,
            ..
        })
    ));
}

#[tokio::test]
async fn atomic_import_handles_repeated_file_edits_beyond_delta_depth() {
    let git = repeated_edit_fixture(600);
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("atomic");

    let head = atomic_import(git.path(), &destination, "refs/heads/main")
        .await
        .unwrap_or_else(|error| {
            let object = match &error {
                AtomicImportError::Stage(StagedImportError::Git(message)) => message
                    .split_ascii_whitespace()
                    .find(|word| word.len() == 40 && word.bytes().all(|b| b.is_ascii_hexdigit())),
                _ => None,
            };
            let count = git_status(git.path(), &["count-objects", "-v"]);
            let fsck = git_status(git.path(), &["fsck", "--connectivity-only", "--no-dangling"]);
            let lookup = object.map(|oid| git_status(git.path(), &["cat-file", "-t", oid]));
            let pack_files: Vec<_> = std::fs::read_dir(git.path().join(".git/objects/pack"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            let gc_log = std::fs::read_to_string(git.path().join(".git/gc.log"));
            panic!("{error:?}; count={count:?}; connectivity={fsck:?}; lookup={lookup:?}; packs={pack_files:?}; gc={gc_log:?}");
        });
    let objects = PackedObjectStore::open(destination.join("storage")).unwrap();
    let content = objects.content_store();
    let reader = RepositoryReader::new(&objects, &content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    reader.validate_complete(envelope.state).await.unwrap();
    let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
    let repository = reader.hydrate(envelope.state).await.unwrap();
    let value = repository
        .view(labels.labels["main"].view)
        .unwrap()
        .tree
        .get("file")
        .expect("final file is visible");
    let expected = (0..256)
        .map(|line| format!("line {line:04}: unchanged fixture content\n"))
        .collect::<String>();
    let expected = format!("0600{}", &expected[4..]);
    assert_eq!(content.get(value.content).unwrap(), expected.as_bytes());
}

#[tokio::test]
async fn atomic_import_reuses_streamed_content_when_a_large_file_moves() {
    let (source, expected) = large_binary_fixture();
    // The second commit compares the old path using its journaled blob and
    // discovers the same provisional content again at the new path.
    std::fs::rename(
        source.path().join("model.bin"),
        source.path().join("moved.bin"),
    )
    .unwrap();
    git(source.path(), &["add", "-A"]);
    git(source.path(), &["commit", "-m", "move large binary"]);
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("atomic");

    let head = atomic_import(source.path(), &destination, "refs/heads/main")
        .await
        .unwrap();
    let objects = PackedObjectStore::open(destination.join("storage")).unwrap();
    let content = objects.content_store();
    let reader = RepositoryReader::new(&objects, &content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
    let repository = reader.hydrate(envelope.state).await.unwrap();
    let tree = &repository.view(labels.labels["main"].view).unwrap().tree;
    assert!(!tree.contains_key("model.bin"));
    let value = tree.get("moved.bin").expect("moved file is visible");

    assert_eq!(content.get(value.content).unwrap(), expected);
}

#[tokio::test]
async fn atomic_import_streams_a_file_above_the_in_memory_import_bound() {
    const LENGTH: usize = 64 * 1024 * 1024 + 1;
    let git = oversized_binary_fixture();
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("atomic");

    // The file is streamed from Git into the store rather than read whole, so the
    // bound on what import holds does not apply to it.
    let head = atomic_import(git.path(), &destination, "refs/heads/main")
        .await
        .unwrap();
    let objects = PackedObjectStore::open(destination.join("storage")).unwrap();
    let content = objects.content_store();
    let reader = RepositoryReader::new(&objects, &content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
    let repository = reader.hydrate(envelope.state).await.unwrap();
    let value = repository
        .view(labels.labels["main"].view)
        .unwrap()
        .tree
        .get("too-large.bin")
        .expect("the file is visible");
    let mut hasher = wheat_core::ContentId::hasher();
    hasher.update(&vec![0; LENGTH]);
    assert_eq!(
        value.content,
        wheat_core::ContentId::from_digest(*hasher.finalize().as_bytes())
    );
    assert_eq!(
        content.logical_length(value.content).unwrap(),
        LENGTH as u64
    );
}

// Stale stages are recognised by a marker opened without following symlinks,
// which only Unix builds do.
#[cfg(unix)]
#[tokio::test]
async fn atomic_import_removes_only_marker_authenticated_stale_stages_for_its_destination() {
    let git = fixture();
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("repository");
    let stale = private_stage(root.path(), "repository", "stale");
    let other_destination = private_stage(root.path(), "elsewhere", "stale");
    let similarly_named_destination = private_stage(root.path(), "repository-copy", "stale");
    let malformed = private_stage(root.path(), "repository", "malformed");
    let missing_marker = private_stage(root.path(), "repository", "missing-marker");
    let marker_directory = private_stage(root.path(), "repository", "marker-directory");
    let marker_symlink = private_stage(root.path(), "repository", "marker-symlink");
    let stage_symlink = private_stage(root.path(), "repository", "stage-symlink");
    let symlink_target = root.path().join("symlink-target");

    for path in [
        &stale,
        &other_destination,
        &similarly_named_destination,
        &malformed,
        &missing_marker,
        &marker_directory,
        &marker_symlink,
        &symlink_target,
    ] {
        std::fs::create_dir(path).unwrap();
        std::fs::write(path.join("sentinel"), b"keep").unwrap();
    }
    std::fs::write(stale.join("stage.marker"), b"wheat-repository-stage-v1\n").unwrap();
    for path in [&other_destination, &similarly_named_destination] {
        std::fs::write(path.join("stage.marker"), b"wheat-repository-stage-v1\n").unwrap();
    }
    std::fs::write(malformed.join("stage.marker"), b"wrong\n").unwrap();
    std::fs::create_dir(marker_directory.join("stage.marker")).unwrap();
    let external_marker = root.path().join("external-marker");
    std::fs::write(&external_marker, b"wheat-repository-stage-v1\n").unwrap();
    symlink(&external_marker, marker_symlink.join("stage.marker")).unwrap();
    symlink(&symlink_target, &stage_symlink).unwrap();

    atomic_import(git.path(), &destination, "refs/heads/main")
        .await
        .unwrap();

    assert!(!stale.exists());
    for path in [
        &other_destination,
        &similarly_named_destination,
        &malformed,
        &missing_marker,
        &marker_directory,
        &marker_symlink,
        &symlink_target,
    ] {
        assert_eq!(std::fs::read(path.join("sentinel")).unwrap(), b"keep");
    }
    assert!(
        stage_symlink
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[tokio::test]
async fn destination_exists_does_not_clean_authenticated_stale_stages() {
    let git = fixture();
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("repository");
    let stale = private_stage(root.path(), "repository", "stale");
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(destination.join("sentinel"), b"keep").unwrap();
    std::fs::create_dir(&stale).unwrap();
    std::fs::write(stale.join("stage.marker"), b"wheat-repository-stage-v1\n").unwrap();
    std::fs::write(stale.join("sentinel"), b"stale").unwrap();

    assert!(matches!(
        atomic_import(git.path(), &destination, "refs/heads/main").await,
        Err(AtomicImportError::DestinationExists(path)) if path == destination
    ));
    assert_eq!(
        std::fs::read(destination.join("sentinel")).unwrap(),
        b"keep"
    );
    assert_eq!(std::fs::read(stale.join("sentinel")).unwrap(), b"stale");
}

#[tokio::test]
async fn repeated_atomic_failures_do_not_accumulate_private_stages() {
    let git = fixture();
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("repository");
    let stale = private_stage(root.path(), "repository", "stale");
    std::fs::create_dir(&stale).unwrap();
    std::fs::write(stale.join("stage.marker"), b"wheat-repository-stage-v1\n").unwrap();

    for _ in 0..3 {
        assert!(
            atomic_import(git.path(), &destination, "refs/heads/missing")
                .await
                .is_err()
        );
        assert!(stage_names(root.path(), "repository").is_empty());
    }
}

#[tokio::test]
async fn atomic_finalization_failure_removes_its_private_stage_and_leaves_no_destination() {
    let git = fixture();
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("repository");

    let error = atomic_import(git.path(), &destination, "refs/heads/missing")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AtomicImportError::Finalize(wheat_git::FinalizeImportError::UnknownWorkingBranch(branch))
            if branch == "refs/heads/missing"
    ));
    assert!(!destination.exists());
    let leftovers = std::fs::read_dir(root.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("wheat-stage-") && name.ends_with(".tmp"))
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "private stages remain: {leftovers:?}");
}

// nextest gives this test its own process: the descriptor limit and the opened
// /dev/null files must not be shared with other tests.
#[cfg(target_os = "linux")]
#[test]
fn packed_index_lookup_distinguishes_descriptor_pressure_from_absence() {
    let repo = fixture();
    git(repo.path(), &["repack", "-ad"]);
    let packed_id = git(repo.path(), &["rev-parse", "HEAD"]);
    let packed_id = gix::ObjectId::from_hex(packed_id.as_bytes()).unwrap();
    // The workspace file is already packed; write a different object to make a
    // loose lookup initialize the pack inventory without loading its index.
    std::fs::write(repo.path().join("loose"), b"loose sentinel\n").unwrap();
    let loose_id = git(repo.path(), &["hash-object", "-w", "loose"]);
    let loose_id = gix::ObjectId::from_hex(loose_id.as_bytes()).unwrap();
    let mut git = gix::open(repo.path()).unwrap();
    git.objects.refresh_never();
    git.find_blob(loose_id).unwrap();

    let mut original = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls receive an initialized rlimit in live storage.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
        0
    );
    let low_limit = libc::rlimit {
        rlim_cur: 64.min(original.rlim_cur),
        ..original
    };
    assert_eq!(
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low_limit) },
        0
    );
    let mut held = Vec::new();
    loop {
        match std::fs::File::open("/dev/null") {
            Ok(file) => held.push(file),
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                break;
            }
        }
    }
    let under_pressure = git.find_commit(packed_id);
    drop(held);
    // SAFETY: restore the previously retrieved limit without changing its hard bound.
    assert_eq!(
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &original) },
        0
    );
    let after_release = git.find_commit(packed_id);
    let error = under_pressure.unwrap_err();
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    loop {
        let current = cause.expect("packed index should report the original EMFILE");
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            assert_eq!(io.raw_os_error(), Some(libc::EMFILE));
            break;
        }
        cause = current.source();
    }
    assert_eq!(after_release.unwrap().id, packed_id);
    let absent = gix::ObjectId::null(packed_id.kind());
    assert!(
        matches!(git.find_object(absent), Err(gix::object::find::existing::Error::NotFound { oid }) if oid == absent)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn atomic_import_propagates_git_source_io_and_can_be_retried() {
    let history = fixture();
    git(history.path(), &["repack", "-ad"]);
    let pack = std::fs::read_dir(history.path().join(".git/objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "pack")
        })
        .unwrap();
    let saved = pack.with_extension("saved");
    std::fs::rename(&pack, &saved).unwrap();
    symlink(pack.file_name().unwrap(), &pack).unwrap();

    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("atomic");
    let error = atomic_import(history.path(), &destination, "refs/heads/main")
        .await
        .unwrap_err();
    assert!(
        matches!(error, AtomicImportError::Stage(StagedImportError::GitSourceIo(ref io))
        if io.source.raw_os_error() == Some(libc::ELOOP)),
        "{error:?}"
    );
    assert!(!destination.exists());

    std::fs::rename(saved, pack).unwrap();
    atomic_import(history.path(), &destination, "refs/heads/main")
        .await
        .unwrap();
}

// The target is reachable only through the annotated tag, so lookup on `main`
// succeeds and cannot produce the error we expect from either importer.
#[cfg(unix)]
#[tokio::test]
async fn annotated_tag_target_io_is_fatal_to_staged_and_direct_import() {
    use wheat_git::{ImportError, import_repository};

    let history = fixture();
    let target = git(
        history.path(),
        &["commit-tree", "HEAD^{tree}", "-m", "tag target"],
    );
    git(
        history.path(),
        &["tag", "-a", "release", "-m", "release", &target],
    );
    git(
        history.path(),
        &["tag", "-a", "noncommit", "-m", "tree tag", "HEAD^{tree}"],
    );
    // Packed tags remember the peeled ID; the importer must still look up
    // that object, even though reading the reference itself succeeds.
    git(history.path(), &["pack-refs", "--all"]);
    let target_path = history
        .path()
        .join(".git/objects")
        .join(&target[..2])
        .join(&target[2..]);
    let saved = target_path.with_extension("saved");
    std::fs::rename(&target_path, &saved).unwrap();
    symlink(target_path.file_name().unwrap(), &target_path).unwrap();

    let root = tempfile::tempdir().unwrap();
    let objects = PackedObjectStore::create(root.path().join("storage")).unwrap();
    let content = objects.content_store();
    let journal = root.path().join("import.sqlite");
    let options = StageImportOptions::default();
    let staged = stage_import(history.path(), &journal, &objects, &content, None, &options)
        .await
        .unwrap_err();
    assert!(
        matches!(staged, StagedImportError::GitSourceIo(ref io) if io.source.raw_os_error() == Some(libc::ELOOP)),
        "{staged:?}"
    );
    assert!(!journal.exists());
    let direct = import_repository(history.path(), &content).unwrap_err();
    assert!(
        matches!(direct, ImportError::GitSourceIo(ref io) if io.source.raw_os_error() == Some(libc::ELOOP)),
        "{direct:?}"
    );

    // A genuinely absent object (unlike the loop) can be skipped. Use a
    // separate journal so restoring the target cannot change its pinned refs.
    std::fs::remove_file(&target_path).unwrap();
    let absent_journal = root.path().join("absent.sqlite");
    let staged = stage_import(
        history.path(),
        &absent_journal,
        &objects,
        &content,
        None,
        &options,
    )
    .await
    .unwrap();
    assert!(!staged.branches.contains_key("refs/tags/release"));
    let direct = import_repository(history.path(), &content).unwrap();
    assert!(!direct.branches.contains_key("refs/tags/release"));

    std::fs::rename(saved, target_path).unwrap();
    let staged = stage_import(history.path(), &journal, &objects, &content, None, &options)
        .await
        .unwrap();
    assert_eq!(
        staged.branches["refs/tags/release"].source_oid,
        oid_bytes(&target)
    );
    assert!(!staged.branches.contains_key("refs/tags/noncommit"));
    let direct = import_repository(history.path(), &content).unwrap();
    assert_eq!(
        direct.branches["refs/tags/release"].tip,
        direct.commits[&oid_bytes(&target)]
    );
    assert!(!direct.branches.contains_key("refs/tags/noncommit"));
}

#[cfg(target_os = "linux")]
#[test]
fn packed_git_source_does_not_keep_descriptors_per_pack() {
    const PACKS: usize = 48;
    let history = fixture();
    git(history.path(), &["repack", "-ad"]);
    let mut ids = Vec::with_capacity(PACKS);
    for number in 0..PACKS {
        std::fs::write(
            history.path().join("pack-fixture"),
            format!("blob {number}\n"),
        )
        .unwrap();
        let oid = git(history.path(), &["hash-object", "-w", "pack-fixture"]);
        let pack_stem = history.path().join(".git/objects/pack/pack");
        use std::io::Write;
        use std::process::Stdio;
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(history.path())
            .arg("pack-objects")
            .arg(pack_stem)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{oid}").unwrap();
        assert!(child.wait().unwrap().success());
        std::fs::remove_file(
            history
                .path()
                .join(".git/objects")
                .join(&oid[..2])
                .join(&oid[2..]),
        )
        .unwrap();
        ids.push(gix::ObjectId::from_hex(oid.as_bytes()).unwrap());
    }

    let descriptor_count = || std::fs::read_dir("/proc/self/fd").unwrap().count();
    let before = descriptor_count();
    let git = gix::open(history.path()).unwrap();
    for (number, id) in ids.into_iter().enumerate() {
        assert_eq!(
            git.find_blob(id).unwrap().data,
            format!("blob {number}\n").as_bytes()
        );
        assert_eq!(
            descriptor_count(),
            before,
            "pack {number} retained a descriptor"
        );
    }
    let metrics = git.objects.store_ref().metrics();
    assert_eq!(metrics.open_reachable_packs, PACKS);
}

#[test]
fn packed_lookup_refreshes_after_discovered_index_disappears() {
    let history = fixture();
    git(history.path(), &["repack", "-ad"]);
    let id = git(history.path(), &["rev-parse", "HEAD"]);
    let id = gix::ObjectId::from_hex(id.as_bytes()).unwrap();
    let pack_dir = history.path().join(".git/objects/pack");
    let index = std::fs::read_dir(&pack_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "idx"))
        .unwrap();
    let repo = gix::open(history.path()).unwrap();
    // Populate the inventory, not the mmaps. The first lookup should observe
    // the removed index and refresh, as it would after Git replaced a pack.
    let store = repo.objects.store_ref();
    store.alternate_db_paths().unwrap();
    assert_eq!(store.metrics().open_reachable_indices, 0);
    let replacement = pack_dir.join("pack-replacement.idx");
    std::fs::rename(
        index.with_extension("pack"),
        replacement.with_extension("pack"),
    )
    .unwrap();
    std::fs::rename(index, replacement).unwrap();
    assert_eq!(repo.find_commit(id).unwrap().id, id);
}
