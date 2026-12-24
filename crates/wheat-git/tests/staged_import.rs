use std::{
    path::Path,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use wheat_core::{EditOperation, ObjectId, RevisionId, ViewId};
use wheat_git::{DEFAULT_STAGE_COMMITS, StageImportOptions, import_repository, stage_import};
use wheat_store::{
    ContentStore, ImmutableObjectStore, LooseObjectStore, ObjectKind, ObjectStoreError,
    PackedObjectStore, RepositoryReader, RetainedSetStore, StoredObject,
};

const RESUME_READ_BUDGET: usize = 192;

#[derive(Clone, Copy)]
enum BatchFault {
    None,
    Error { batch: usize, after_writes: usize },
    MissingSuccess { batch: usize },
}

struct ObservedStore {
    inner: LooseObjectStore,
    batches: AtomicUsize,
    fault: BatchFault,
}

struct BlockedGetStore {
    inner: LooseObjectStore,
    blocked: ObjectId,
}

struct CountingGetStore {
    inner: LooseObjectStore,
    gets: AtomicUsize,
    content_map_nodes: AtomicUsize,
}

impl CountingGetStore {
    fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            inner: LooseObjectStore::new(path),
            gets: AtomicUsize::new(0),
            content_map_nodes: AtomicUsize::new(0),
        }
    }
}

impl ObservedStore {
    fn new(path: impl Into<std::path::PathBuf>, fault: BatchFault) -> Self {
        Self {
            inner: LooseObjectStore::new(path),
            batches: AtomicUsize::new(0),
            fault,
        }
    }
}

#[async_trait]
impl ImmutableObjectStore for ObservedStore {
    fn structural_publication_store(&self) -> Option<&dyn wheat_store::StructuralPublicationStore> {
        self.inner.structural_publication_store()
    }

    async fn put_if_absent(
        &self,
        id: ObjectId,
        canonical_bytes: &[u8],
    ) -> Result<(), ObjectStoreError> {
        self.inner.put_if_absent(id, canonical_bytes).await
    }

    async fn put_batch(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ObjectStoreError> {
        let batch = self.batches.fetch_add(1, Ordering::SeqCst) + 1;
        match self.fault {
            BatchFault::Error {
                batch: failed,
                after_writes,
            } if batch == failed => {
                for (id, bytes) in objects.iter().take(after_writes) {
                    self.inner.put_if_absent(*id, bytes).await?;
                }
                Err(ObjectStoreError::Backend("injected batch failure".into()))
            }
            // Simulate a backend that acknowledges the write without publishing
            // any of the requested objects. Post-flush authentication must catch it.
            BatchFault::MissingSuccess { batch: failed } if batch == failed => Ok(()),
            _ => self.inner.put_batch(objects, concurrency).await,
        }
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        self.inner.get(id).await
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        self.inner.exists_many(ids).await
    }
}

#[async_trait]
impl ImmutableObjectStore for CountingGetStore {
    fn structural_publication_store(&self) -> Option<&dyn wheat_store::StructuralPublicationStore> {
        self.inner.structural_publication_store()
    }

    async fn put_if_absent(
        &self,
        id: ObjectId,
        canonical_bytes: &[u8],
    ) -> Result<(), ObjectStoreError> {
        self.inner.put_if_absent(id, canonical_bytes).await
    }

    async fn put_batch(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ObjectStoreError> {
        self.inner.put_batch(objects, concurrency).await
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        let object = self.inner.get(id).await?;
        if object.kind == ObjectKind::ContentMapNode {
            self.content_map_nodes.fetch_add(1, Ordering::SeqCst);
        }
        Ok(object)
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        self.inner.exists_many(ids).await
    }
}

#[async_trait]
impl ImmutableObjectStore for BlockedGetStore {
    async fn put_if_absent(
        &self,
        id: ObjectId,
        canonical_bytes: &[u8],
    ) -> Result<(), ObjectStoreError> {
        self.inner.put_if_absent(id, canonical_bytes).await
    }

    async fn put_batch(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ObjectStoreError> {
        self.inner.put_batch(objects, concurrency).await
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        if id == self.blocked {
            return Err(ObjectStoreError::Missing(id));
        }
        self.inner.get(id).await
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        self.inner.exists_many(ids).await
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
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
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}
fn linear_fixture(commits: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-b", "main"]);
    // This many commits start Git's background repack, which removes object
    // directories the next commit is about to write in.
    git(dir.path(), &["config", "maintenance.auto", "false"]);
    git(dir.path(), &["config", "gc.auto", "0"]);
    for number in 0..commits {
        std::fs::write(dir.path().join("file"), number.to_string()).unwrap();
        git(dir.path(), &["add", "file"]);
        git(dir.path(), &["commit", "-m", "next"]);
    }
    dir
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-b", "main"]);
    std::fs::write(dir.path().join("file"), b"same").unwrap();
    std::fs::write(dir.path().join("duplicate"), b"same").unwrap();
    std::fs::write(dir.path().join("text"), b"one\r\ntwo\rthree\n").unwrap();
    std::fs::write(dir.path().join("script"), b"#!/bin/sh\r\necho ok\r").unwrap();
    std::fs::write(dir.path().join("binary"), b"nul\0raw\r\n\xff").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["update-index", "--chmod=+x", "script"]);
    let shared_oid = git(dir.path(), &["hash-object", "text"]);
    git(
        dir.path(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{shared_oid},link"),
        ],
    );
    git(dir.path(), &["commit", "-m", "root"]);
    git(dir.path(), &["update-index", "--chmod=+x", "text"]);
    git(dir.path(), &["commit", "-m", "chmod only"]);
    git(dir.path(), &["checkout", "-b", "feature"]);
    git(dir.path(), &["rm", "duplicate"]);
    git(dir.path(), &["commit", "-m", "delete duplicate"]);
    git(dir.path(), &["checkout", "main"]);
    std::fs::write(dir.path().join("other"), b"other").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-m", "main"]);
    git(dir.path(), &["merge", "--no-ff", "feature", "-m", "merge"]);
    dir
}

#[tokio::test]
async fn interrupted_staging_matches_reference_commit_identities() {
    let git = fixture();
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let journal = dir.path().join("import.sqlite");
    let reference = import_repository(git.path(), &content).unwrap();
    stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        Some(1),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    // Probe every canonical view, not just the chosen branch tip. Matching IDs
    // imply equal canonical records and all historical selections/content roots.
    let reader = RepositoryReader::new(&objects, &content);
    for expected in reference.commits.values() {
        let revision = reader.revision(expected.revision_id).await.unwrap();
        assert_eq!(revision.change_id, expected.change_id);
        let view = reader.view(expected.resulting_view).await.unwrap();
        assert_eq!(view.id(), expected.resulting_view);
    }
    stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(
        !dir.path().join("repository.head").exists(),
        "staging must not publish"
    );
}

#[tokio::test]
async fn packed_restart_resume_matches_loose_reference_and_never_checkpoints_missing_objects() {
    let git = fixture();
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("import.sqlite");
    let reference_content = ContentStore::new(directory.path().join("reference-content"));
    let reference = import_repository(git.path(), &reference_content).unwrap();

    {
        let objects = PackedObjectStore::create(directory.path().join("packed")).unwrap();
        let content = objects.content_store();
        stage_import(
            git.path(),
            &journal,
            &objects,
            &content,
            Some(1),
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
        drop(content);
        objects.close().unwrap();
    }
    let objects = PackedObjectStore::open(directory.path().join("packed")).unwrap();
    let content = objects.content_store();
    let resumed = stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(resumed.complete);

    // The journal cannot be authoritative: every completed mapping must reopen
    // solely from its durable segments and pass typed reads.
    let reader = RepositoryReader::new(&objects, &content);
    for expected in reference.commits.values() {
        assert_eq!(
            reader
                .revision(expected.revision_id)
                .await
                .unwrap()
                .change_id,
            expected.change_id
        );
        assert_eq!(
            reader.view(expected.resulting_view).await.unwrap().id(),
            expected.resulting_view
        );
    }
}

#[tokio::test]
async fn sixteen_independent_guarded_edits_match_direct_import() {
    let git = tempfile::tempdir().unwrap();
    self::git(git.path(), &["init", "-b", "main"]);
    for index in 0..16 {
        std::fs::write(
            git.path().join(format!("file-{index:02}.txt")),
            "before\nshared\n",
        )
        .unwrap();
    }
    self::git(git.path(), &["add", "."]);
    self::git(git.path(), &["commit", "-m", "base"]);
    for index in 0..16 {
        std::fs::write(
            git.path().join(format!("file-{index:02}.txt")),
            format!("after {index}\nshared\n"),
        )
        .unwrap();
    }
    self::git(git.path(), &["add", "."]);
    self::git(git.path(), &["commit", "-m", "sixteen guarded edits"]);

    let direct_content_dir = tempfile::tempdir().unwrap();
    let direct_content = ContentStore::new(direct_content_dir.path());
    let direct = import_repository(git.path(), &direct_content).unwrap();
    let staged_dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(staged_dir.path().join("objects"));
    let staged_content = ContentStore::new(staged_dir.path().join("content"));
    stage_import(
        git.path(),
        staged_dir.path().join("journal.sqlite"),
        &objects,
        &staged_content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();

    let tip = self::git(git.path(), &["rev-parse", "HEAD"]);
    let tip = tip
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect::<Vec<_>>();
    let expected = &direct.commits[&tip];
    let reader = RepositoryReader::new(&objects, &staged_content);
    let revision = reader.revision(expected.revision_id).await.unwrap();
    assert_eq!(revision.edits.len(), 16);
    assert_eq!(revision.change_id, expected.change_id);
    assert_eq!(
        reader.view(expected.resulting_view).await.unwrap().id(),
        expected.resulting_view
    );
}

#[tokio::test]
async fn repeated_line_deletion_uses_a_conservative_guarded_envelope() {
    let git = tempfile::tempdir().unwrap();
    self::git(git.path(), &["init", "-b", "main"]);
    std::fs::write(
        git.path().join("repeated.txt"),
        b"head\nrepeat\nrepeat\ntail\n",
    )
    .unwrap();
    self::git(git.path(), &["add", "repeated.txt"]);
    self::git(git.path(), &["commit", "-m", "base"]);
    std::fs::write(git.path().join("repeated.txt"), b"head\nrepeat\ntail\n").unwrap();
    self::git(git.path(), &["add", "repeated.txt"]);
    self::git(git.path(), &["commit", "-m", "ambiguous deletion"]);
    let commit = self::git(git.path(), &["rev-parse", "HEAD"]);

    let output = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(output.path().join("objects"));
    let content = ContentStore::new(output.path().join("content"));
    let staged = stage_import(
        git.path(),
        output.path().join("journal.sqlite"),
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(staged.complete);

    let tip = commit
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect::<Vec<_>>();
    let native = staged
        .branches
        .values()
        .find(|branch| branch.source_oid == tip)
        .and_then(|branch| branch.native)
        .unwrap();
    let reader = RepositoryReader::new(&objects, &content);
    let revision = reader.revision(native.revision_id).await.unwrap();
    assert_eq!(revision.edits.len(), 1);
    let edit = reader.edit(*revision.edits.first().unwrap()).await.unwrap();
    let EditOperation::GuardedText {
        expected,
        replacement,
        ..
    } = edit.operation
    else {
        panic!("repeated text deletion must remain guarded")
    };
    assert_eq!(content.get(expected).unwrap(), b"repeat\nrepeat\n");
    assert_eq!(content.get(replacement).unwrap(), b"repeat\n");
}

#[tokio::test]
async fn dependent_linear_commits_share_one_bounded_acknowledgement_batch() {
    let git = linear_fixture(8);
    let dir = tempfile::tempdir().unwrap();
    let objects = ObservedStore::new(dir.path().join("objects"), BatchFault::None);
    let content = ContentStore::new(dir.path().join("content"));
    let result = stage_import(
        git.path(),
        dir.path().join("import.sqlite"),
        &objects,
        &content,
        Some(8),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();

    assert!(result.complete);
    assert_eq!(result.completed_commits, 8);
    assert_eq!(objects.batches.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failed_batch_flush_completes_nothing_and_resume_is_idempotent() {
    let git = linear_fixture(4);
    let dir = tempfile::tempdir().unwrap();
    let journal_path = dir.path().join("import.sqlite");
    let objects = ObservedStore::new(
        dir.path().join("objects"),
        BatchFault::Error {
            batch: 2,
            after_writes: 1,
        },
    );
    let content = ContentStore::new(dir.path().join("content"));

    assert!(
        stage_import(
            git.path(),
            &journal_path,
            &objects,
            &content,
            Some(4),
            &StageImportOptions::default()
        )
        .await
        .is_err()
    );
    let completed: i64 = rusqlite::Connection::open(&journal_path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM work WHERE status = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(completed, 0);

    let resumed = stage_import(
        git.path(),
        &journal_path,
        &objects,
        &content,
        Some(4),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(resumed.complete);
    assert_eq!(resumed.completed_commits, 4);
    let repeated = stage_import(
        git.path(),
        &journal_path,
        &objects,
        &content,
        Some(4),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(repeated, resumed);
}

#[tokio::test]
async fn invalid_completed_frontier_prevents_prepared_descendant_promotion() {
    let git = linear_fixture(3);
    let dir = tempfile::tempdir().unwrap();
    let journal_path = dir.path().join("import.sqlite");
    let object_path = dir.path().join("objects");
    let objects = LooseObjectStore::new(&object_path);
    let content = ContentStore::new(dir.path().join("content"));
    let staged = stage_import(
        git.path(),
        &journal_path,
        &objects,
        &content,
        Some(2),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(staged.completed_commits, 2);
    assert_eq!(staged.pending_commits, 1);

    let connection = rusqlite::Connection::open(&journal_path).unwrap();
    let blocked: Vec<u8> = connection
        .query_row(
            "SELECT parent.revision_id FROM work child \
             JOIN work_parent edge ON edge.oid = child.oid AND edge.position = 0 \
             JOIN work parent ON parent.oid = edge.parent_oid \
             WHERE child.status = 0 AND parent.status = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(connection);

    let objects = BlockedGetStore {
        inner: LooseObjectStore::new(object_path),
        blocked: ObjectId::from_digest(blocked.try_into().unwrap()),
    };
    assert!(
        stage_import(
            git.path(),
            &journal_path,
            &objects,
            &content,
            Some(1),
            &StageImportOptions::default()
        )
        .await
        .is_err()
    );
    let connection = rusqlite::Connection::open(&journal_path).unwrap();
    let pending: i64 = connection
        .query_row("SELECT COUNT(*) FROM work WHERE status = 0", [], |row| {
            row.get(0)
        })
        .unwrap();
    let prepared: i64 = connection
        .query_row("SELECT COUNT(*) FROM prepared_work", [], |row| row.get(0))
        .unwrap();
    assert_eq!(pending, 1);
    assert_eq!(prepared, 0);
}

#[tokio::test]
async fn nominally_successful_flush_with_a_missing_object_completes_nothing() {
    let git = linear_fixture(2);
    let dir = tempfile::tempdir().unwrap();
    let journal_path = dir.path().join("import.sqlite");
    let objects = ObservedStore::new(
        dir.path().join("objects"),
        BatchFault::MissingSuccess { batch: 2 },
    );
    let content = ContentStore::new(dir.path().join("content"));

    assert!(
        stage_import(
            git.path(),
            &journal_path,
            &objects,
            &content,
            Some(2),
            &StageImportOptions::default()
        )
        .await
        .is_err()
    );
    let connection = rusqlite::Connection::open(&journal_path).unwrap();
    let completed: i64 = connection
        .query_row("SELECT COUNT(*) FROM work WHERE status = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(completed, 0);
}

#[tokio::test]
async fn packed_resume_authenticates_and_promotes_prepared_mappings_after_reopen() {
    let git = linear_fixture(3);
    let dir = tempfile::tempdir().unwrap();
    let journal_path = dir.path().join("import.sqlite");
    let storage = dir.path().join("packed");

    let staged = {
        let objects = PackedObjectStore::create(&storage).unwrap();
        let content = objects.content_store();
        let staged = stage_import(
            git.path(),
            &journal_path,
            &objects,
            &content,
            Some(3),
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
        assert!(staged.complete);
        drop(content);
        objects.close().unwrap();
        staged
    };

    // Model the durable journal boundary left by a crash after preparation and
    // object flush but before the mappings were promoted to completed work.
    let mut connection = rusqlite::Connection::open(&journal_path).unwrap();
    let transaction = connection.transaction().unwrap();
    transaction
        .execute_batch(
            "INSERT INTO prepared_work(oid, change_id, revision_id, view_id, application_id) \
             SELECT oid, change_id, revision_id, view_id, application_id FROM work WHERE status = 1; \
             UPDATE work SET status = 0, change_id = NULL, revision_id = NULL, view_id = NULL, application_id = NULL;",
        )
        .unwrap();
    transaction.commit().unwrap();
    drop(connection);

    let objects = PackedObjectStore::open(&storage).unwrap();
    let content = objects.content_store();
    let resumed = stage_import(
        git.path(),
        &journal_path,
        &objects,
        &content,
        Some(0),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(resumed, staged);
    let repeated = stage_import(
        git.path(),
        &journal_path,
        &objects,
        &content,
        Some(0),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(repeated, staged);

    // Authentication and promotion must use reopened packed bytes, rather than
    // invocation-local buffers or the prepared journal rows as authority.
    let connection = rusqlite::Connection::open(&journal_path).unwrap();
    let mappings = {
        let mut statement = connection
            .prepare("SELECT revision_id, view_id FROM work ORDER BY sequence")
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    drop(connection);
    let reader = RepositoryReader::new(&objects, &content);
    for (revision, view) in mappings {
        let revision = RevisionId::from_digest(revision.try_into().unwrap());
        let view = ViewId::from_digest(view.try_into().unwrap());
        assert_eq!(reader.revision(revision).await.unwrap().id(), revision);
        assert_eq!(reader.view(view).await.unwrap().id(), view);
    }
}

#[tokio::test]
async fn resume_promotes_fully_durable_prepared_mappings_idempotently() {
    let git = linear_fixture(3);
    let dir = tempfile::tempdir().unwrap();
    let journal_path = dir.path().join("import.sqlite");
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let staged = stage_import(
        git.path(),
        &journal_path,
        &objects,
        &content,
        Some(3),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(staged.complete);

    let mut connection = rusqlite::Connection::open(&journal_path).unwrap();
    let transaction = connection.transaction().unwrap();
    transaction
        .execute_batch(
            "INSERT INTO prepared_work(oid, change_id, revision_id, view_id, application_id) \
             SELECT oid, change_id, revision_id, view_id, application_id FROM work WHERE status = 1; \
             UPDATE work SET status = 0, change_id = NULL, revision_id = NULL, view_id = NULL, application_id = NULL;",
        )
        .unwrap();
    transaction.commit().unwrap();
    drop(connection);

    let resumed = stage_import(
        git.path(),
        &journal_path,
        &objects,
        &content,
        Some(0),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(resumed, staged);
    let repeated = stage_import(
        git.path(),
        &journal_path,
        &objects,
        &content,
        Some(0),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(repeated, staged);
}

/// Finalization gathers every view's content into the aggregate by diffing each view's
/// map against its composition parent's: about one whole map for the root commit plus
/// a few nodes per later commit, not a whole map per commit. The history branches and
/// merges, and finalization visits commits in object-ID order, so nothing follows
/// history order.
#[tokio::test]
async fn finalization_reads_each_views_content_change_not_its_whole_map() {
    use wheat_git::{FinalizePhase, finalize_import_with_observer};
    use wheat_store::LocalPublicationStore;

    const WIDE: usize = 512;
    const PER_BRANCH: usize = 10;
    let source = tempfile::tempdir().unwrap();
    let source = source.path();
    git(source, &["init", "-b", "main"]);
    for index in 0..WIDE {
        std::fs::write(source.join(format!("f{index}")), format!("file {index}\n")).unwrap();
    }
    git(source, &["add", "."]);
    git(source, &["commit", "-m", "wide"]);
    git(source, &["branch", "feature"]);
    for (branch, offset) in [("main", 0), ("feature", PER_BRANCH)] {
        git(source, &["checkout", branch]);
        for index in offset..offset + PER_BRANCH {
            std::fs::write(
                source.join(format!("f{index}")),
                format!("changed {index}\n"),
            )
            .unwrap();
            git(source, &["commit", "-am", "change"]);
        }
    }
    git(source, &["checkout", "main"]);
    git(source, &["merge", "--no-ff", "feature", "-m", "merge"]);
    let commits = 1 + 2 * PER_BRANCH + 1;

    let dir = tempfile::tempdir().unwrap();
    let journal_path = dir.path().join("import.sqlite");
    let objects = CountingGetStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let staged = stage_import(
        source,
        &journal_path,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(staged.complete);
    assert_eq!(staged.completed_commits, commits);

    // The size of one whole map: the nodes a cursor over the merged view reads.
    let tip = staged.branches["refs/heads/main"].native.unwrap().view_id;
    let reader = RepositoryReader::new(&objects, &content);
    let tip_content = reader.view(tip).await.unwrap().required_content;
    objects.content_map_nodes.store(0, Ordering::SeqCst);
    let mut cursor = wheat_store::ContentMapStore::new(&objects)
        .cursor(tip_content)
        .await
        .unwrap();
    while cursor.next().await.unwrap().is_some() {}
    let whole_map = objects.content_map_nodes.load(Ordering::SeqCst);
    assert!(whole_map > 100, "{whole_map} nodes in a {WIDE}-blob map");

    // Content-map reads between the start of accumulation and the next phase.
    let heads = LocalPublicationStore::new(dir.path().join("repository.head"));
    let mut accumulation = None;
    finalize_import_with_observer(
        source,
        &journal_path,
        &objects,
        &content,
        &heads,
        "refs/heads/main",
        &StageImportOptions::default(),
        |phase| {
            let reads = objects.content_map_nodes.load(Ordering::SeqCst);
            match phase {
                FinalizePhase::JournalAuthenticationAccumulation => accumulation = Some(reads),
                FinalizePhase::AggregateSetConstruction => {
                    accumulation = accumulation.map(|start| reads - start);
                }
                _ => {}
            }
        },
    )
    .await
    .unwrap();
    let reads = accumulation.unwrap();
    // The root commit's diff from the empty map reads the whole map; a commit changing
    // one blob reads the two roots and a child or two on each side; the merge brings in
    // ten changed blobs at once.
    let budget = whole_map + 6 * commits + 2 * PER_BRANCH;
    assert!(
        reads <= budget,
        "finalization read {reads} content-map nodes for {commits} commits over a {whole_map}-node map; budget {budget}"
    );
}

#[tokio::test]
async fn default_stage_budget_leaves_large_history_incomplete_then_resumes() {
    let git = linear_fixture(DEFAULT_STAGE_COMMITS + 1);
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let journal = dir.path().join("import.sqlite");
    let first = stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(!first.complete);
    assert!(first.pending_commits > 0 || first.discovery_pending);
    let mut result = first;
    while !result.complete {
        result = stage_import(
            git.path(),
            &journal,
            &objects,
            &content,
            None,
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
    }
    assert_eq!(result.completed_commits, DEFAULT_STAGE_COMMITS + 1);
}

#[tokio::test]
async fn bounded_resume_does_not_reauthenticate_the_completed_prefix() {
    let git = linear_fixture(DEFAULT_STAGE_COMMITS + 1);
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("import.sqlite");
    let objects = CountingGetStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));

    let first = stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(first.completed_commits, DEFAULT_STAGE_COMMITS);
    assert!(!first.complete);

    objects.gets.store(0, Ordering::SeqCst);
    let resumed = stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(resumed.complete);
    let resume_gets = objects.gets.load(Ordering::SeqCst);
    assert!(
        resume_gets <= RESUME_READ_BUDGET,
        "one-commit resume read {resume_gets} objects, exceeding the {RESUME_READ_BUDGET}-read budget for a {DEFAULT_STAGE_COMMITS}-commit prefix"
    );
}

#[tokio::test]
async fn oversized_stage_budget_is_capped_and_resumable() {
    let git = linear_fixture(DEFAULT_STAGE_COMMITS + 1);
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let journal = dir.path().join("import.sqlite");

    let first = stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        Some(DEFAULT_STAGE_COMMITS + 100),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(first.completed_commits, DEFAULT_STAGE_COMMITS);
    assert!(!first.complete);

    let resumed = stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        Some(DEFAULT_STAGE_COMMITS + 100),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(resumed.complete);
    assert_eq!(resumed.completed_commits, DEFAULT_STAGE_COMMITS + 1);
}

#[tokio::test]
async fn resume_rejects_changed_source_refs() {
    let git = fixture();
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let journal = dir.path().join("import.sqlite");
    stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        Some(1),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    self::git(git.path(), &["commit", "--allow-empty", "-m", "moved"]);
    assert!(
        stage_import(
            git.path(),
            &journal,
            &objects,
            &content,
            None,
            &StageImportOptions::default()
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn finalization_observer_orders_success_and_stops_on_preflight_failure() {
    use wheat_git::{FinalizePhase, finalize_import_with_observer};
    use wheat_store::{LocalPublicationStore, PublicationError, PublicationStore};

    let git = fixture();
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("repository.head"));
    let journal = dir.path().join("import.sqlite");

    stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        Some(1),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    let mut failed_phases = Vec::new();
    assert!(
        finalize_import_with_observer(
            git.path(),
            &journal,
            &objects,
            &content,
            &heads,
            "refs/heads/main",
            &StageImportOptions::default(),
            |phase| failed_phases.push(phase),
        )
        .await
        .is_err()
    );
    assert_eq!(failed_phases, vec![FinalizePhase::Preflight]);
    assert!(matches!(heads.read(), Err(PublicationError::Missing)));

    stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    let mut phases = Vec::new();
    finalize_import_with_observer(
        git.path(),
        &journal,
        &objects,
        &content,
        &heads,
        "refs/heads/main",
        &StageImportOptions::default(),
        |phase| phases.push(phase),
    )
    .await
    .unwrap();
    assert_eq!(
        phases,
        vec![
            FinalizePhase::Preflight,
            FinalizePhase::JournalAuthenticationAccumulation,
            FinalizePhase::AggregateSetConstruction,
            FinalizePhase::BatchFlush,
            FinalizePhase::PrepareEnvelopeValidation,
            FinalizePhase::HeadInitialize,
        ]
    );
}

#[tokio::test]
async fn finalization_retains_branches_without_journal_and_refuses_partial_import() {
    use wheat_git::finalize_import;
    use wheat_store::{LocalPublicationStore, PublicationError, PublicationStore};
    let git = fixture();
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("repository.head"));
    let journal = dir.path().join("import.sqlite");
    let reference = import_repository(git.path(), &content).unwrap();
    stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        Some(1),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(
        finalize_import(
            git.path(),
            &journal,
            &objects,
            &content,
            &heads,
            "refs/heads/main",
            &StageImportOptions::default()
        )
        .await
        .is_err()
    );
    assert!(matches!(heads.read(), Err(PublicationError::Missing)));
    stage_import(
        git.path(),
        &journal,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    let head = finalize_import(
        git.path(),
        &journal,
        &objects,
        &content,
        &heads,
        "refs/heads/main",
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        finalize_import(
            git.path(),
            &journal,
            &objects,
            &content,
            &heads,
            "refs/heads/main",
            &StageImportOptions::default()
        )
        .await
        .unwrap(),
        head
    );
    std::fs::rename(&journal, dir.path().join("inspection.sqlite")).unwrap();
    let reader = RepositoryReader::new(&objects, &content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
    assert_eq!(labels.labels.len(), 2);
    for (full_ref, branch) in reference.branches {
        let label_name = wheat_git::ref_to_label_name(&full_ref);
        let label = &labels.labels[label_name];
        assert_eq!(label.view, branch.tip.resulting_view);
        assert_eq!(label.original_git_ref.as_deref(), Some(full_ref.as_str()));
    }
    let state = reader.state(envelope.state).await.unwrap();
    assert!(
        RetainedSetStore::new(&objects)
            .contains(state.retained_views, labels.labels["main"].view.into())
            .await
            .unwrap()
    );
    reader.validate_complete(envelope.state).await.unwrap();
    // Complete-state validation above proves the aggregate contains every historical
    // edit/evidence reference even though individual views contain visible tree content only.
}

/// `count` CRLF lines of text, past the threshold at which Git blobs are streamed.
fn long_crlf_text(count: usize) -> Vec<u8> {
    let mut text = Vec::new();
    for line in 0..count {
        text.extend_from_slice(format!("line {line:08}\r\n").as_bytes());
    }
    text
}

#[tokio::test]
async fn long_blobs_stream_into_whole_file_edits_and_map_their_content() {
    let threshold = usize::try_from(wheat_core::CHUNKED_CONTENT_THRESHOLD).unwrap();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-b", "main"]);
    // Each line is 15 bytes raw and 14 canonical, so the canonical text is past the
    // threshold too.
    let text = long_crlf_text(threshold / 14 + 1);
    let binary = (0..threshold + (1 << 20))
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    std::fs::write(repo.path().join("long.txt"), &text).unwrap();
    std::fs::write(repo.path().join("long.bin"), &binary).unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-m", "long files"]);
    let first_text = git(repo.path(), &["rev-parse", "HEAD:long.txt"]);

    // The text changes, and the binary file is replaced by a short one.
    let mut changed = text.clone();
    changed.extend_from_slice(b"one more\r\n");
    std::fs::write(repo.path().join("long.txt"), &changed).unwrap();
    std::fs::write(repo.path().join("long.bin"), b"short\0").unwrap();
    git(repo.path(), &["commit", "-am", "change them"]);
    let tip = hex_bytes(&git(repo.path(), &["rev-parse", "HEAD"]));

    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let journal = dir.path().join("import.sqlite");
    stage_import(
        repo.path(),
        &journal,
        &objects,
        &content,
        Some(1),
        &StageImportOptions::default(),
    )
    .await
    .unwrap();

    // The first commit stored the text canonicalized, and the journal maps its blob.
    let canonical = |text: &[u8]| {
        text.iter()
            .copied()
            .filter(|byte| *byte != b'\r')
            .collect::<Vec<_>>()
    };
    let id = |bytes: &[u8]| {
        let mut hasher = wheat_core::ContentId::hasher();
        hasher.update(bytes);
        wheat_core::ContentId::from_digest(*hasher.finalize().as_bytes())
    };
    let value = |content| {
        Some(wheat_core::FileValue {
            content,
            kind: wheat_core::FileKind::Regular,
        })
    };
    let first = canonical(&text);
    let mapped: Vec<u8> = rusqlite::Connection::open(&journal)
        .unwrap()
        .query_row(
            "SELECT content FROM blob_content WHERE oid = ?1 AND symlink = 0",
            [hex_bytes(&first_text)],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mapped, id(&first).as_bytes());
    assert_eq!(
        content.logical_length(id(&first)).unwrap(),
        first.len() as u64
    );
    assert_eq!(
        content.logical_length(id(&binary)).unwrap(),
        binary.len() as u64
    );

    // Resuming takes the first text's value from the journal, as the second commit's
    // before side, and records each file as one whole-file replacement.
    let staged = stage_import(
        repo.path(),
        &journal,
        &objects,
        &content,
        None,
        &StageImportOptions::default(),
    )
    .await
    .unwrap();
    let native = staged
        .branches
        .values()
        .find(|branch| branch.source_oid == tip)
        .and_then(|branch| branch.native)
        .unwrap();
    let reader = RepositoryReader::new(&objects, &content);
    let revision = reader.revision(native.revision_id).await.unwrap();
    let mut operations = Vec::new();
    for edit in &revision.edits {
        let edit = reader.edit(*edit).await.unwrap();
        operations.push((edit.path.clone(), edit.operation.clone()));
    }
    operations.sort_by(|a, b| a.0.cmp(&b.0));
    let second = canonical(&changed);
    assert_eq!(
        operations,
        [
            (
                "long.bin".to_owned(),
                EditOperation::ExactFile {
                    expected: value(id(&binary)),
                    replacement: value(id(b"short\0")),
                }
            ),
            (
                "long.txt".to_owned(),
                EditOperation::ExactFile {
                    expected: value(id(&first)),
                    replacement: value(id(&second)),
                }
            ),
        ]
    );
    assert_eq!(
        content.logical_length(id(&second)).unwrap(),
        second.len() as u64
    );
    assert!(content.observed_contains(id(b"short\0")));
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
        .collect()
}

fn dated_git(root: &Path, args: &[&str], tick: &mut u32) -> String {
    *tick += 1;
    let date = format!("2024-01-01T00:{:02}:{:02}+00:00", *tick / 60, *tick % 60);
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}

/// A history with fixed dates, so its commit IDs, and every Wheat ID derived from
/// them, are the same on every run: three branches, two merges and a tag.
pub(crate) fn branchy_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut tick = 0;
    let commit = |name: &str, body: &str, tick: &mut u32| {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        dated_git(root, &["add", "."], tick);
        dated_git(root, &["commit", "-m", body], tick);
    };
    dated_git(root, &["init", "-b", "main"], &mut tick);
    for number in 0..4 {
        commit("main.txt", &format!("main {number}"), &mut tick);
    }
    dated_git(root, &["checkout", "-b", "feature"], &mut tick);
    for number in 0..3 {
        commit(
            &format!("feature/{number}.txt"),
            &format!("feature {number}"),
            &mut tick,
        );
    }
    dated_git(root, &["checkout", "main"], &mut tick);
    commit("main.txt", "main 4", &mut tick);
    dated_git(
        root,
        &["merge", "--no-ff", "feature", "-m", "merge feature"],
        &mut tick,
    );
    dated_git(root, &["checkout", "-b", "release", "HEAD~2"], &mut tick);
    commit("release.txt", "release 0", &mut tick);
    dated_git(root, &["tag", "v1"], &mut tick);
    commit("main.txt", "release fix", &mut tick);
    dated_git(root, &["checkout", "feature"], &mut tick);
    commit("feature/3.txt", "feature 3", &mut tick);
    dated_git(
        root,
        &["merge", "--no-ff", "release", "-m", "merge release"],
        &mut tick,
    );
    dated_git(root, &["checkout", "main"], &mut tick);
    dir
}

/// The envelope a complete import of [`branchy_fixture`] publishes. Finalization is
/// deterministic, so a change in how it builds the state must keep this exact ID.
const BRANCHY_ENVELOPE: &str = "73c5a1ff256814a71e1dffcf894a3ab2b7faa093fc24c077760397c5306b3143";

#[tokio::test]
async fn finalization_publishes_the_same_envelope_bit_for_bit() {
    use wheat_git::finalize_import;
    use wheat_store::LocalPublicationStore;
    let git = branchy_fixture();
    let dir = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(dir.path().join("objects"));
    let content = ContentStore::new(dir.path().join("content"));
    let heads = LocalPublicationStore::new(dir.path().join("repository.head"));
    let journal = dir.path().join("import.sqlite");
    let options = StageImportOptions::default();
    stage_import(git.path(), &journal, &objects, &content, None, &options)
        .await
        .unwrap();
    let head = finalize_import(
        git.path(),
        &journal,
        &objects,
        &content,
        &heads,
        "refs/heads/main",
        &options,
    )
    .await
    .unwrap();
    let reader = RepositoryReader::new(&objects, &content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    reader.validate_complete(envelope.state).await.unwrap();
    assert_eq!(head.envelope.to_string(), BRANCHY_ENVELOPE);
}
