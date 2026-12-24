//! Staged imports that outlive their source's refs or start from another import's
//! history: a rollover re-pins a journal to moved refs, a fork's journal is seeded
//! with its upstream's mappings, and a fork is finalized into its upstream's network.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use wheat_core::{FileKind, ObjectId, VerifiedContent};
use wheat_git::{
    StageImportOptions, StagedImportError, finalize_import, finalize_into_network,
    journal::{ImportJournal, JournalError, NativeResult},
    lfs::{BlobResolver, BlobResolverError, LfsRequest, ResolvedBlob},
    open_journal, stage_import, stage_import_rollover,
};
use wheat_store::{
    ContentStore, ImmutableObjectStore, LocalPublicationStore, ObjectStoreError, PackedObjectStore,
    PublicationStore, RepositoryReader, RetainedSetStore, StoredObject,
};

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
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

/// Writes `files` and commits them; returns the commit's ID bytes.
fn commit(root: &Path, files: &[(&str, &[u8])], message: &str) -> Vec<u8> {
    for (path, bytes) in files {
        std::fs::write(root.join(path), bytes).unwrap();
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", message]);
    hex::decode(git(root, &["rev-parse", "HEAD"])).unwrap()
}

fn repository() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-q", "-b", "main"]);
    root
}

/// A clone of `upstream` with the same local branches and no remote-tracking ones.
fn fork_of(upstream: &Path) -> tempfile::TempDir {
    let fork = tempfile::tempdir().unwrap();
    git(
        upstream,
        &["clone", "-q", ".", fork.path().to_str().unwrap()],
    );
    git(fork.path(), &["remote", "remove", "origin"]);
    fork
}

/// One store of objects and content, shared like a fork network's.
struct Network {
    _directory: tempfile::TempDir,
    root: PathBuf,
    objects: PackedObjectStore,
    content: ContentStore,
}

impl Network {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let objects = PackedObjectStore::create(root.join("storage")).unwrap();
        let content = objects.content_store();
        Self {
            _directory: directory,
            root,
            objects,
            content,
        }
    }

    fn journal(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.sqlite"))
    }
}

/// Stages `git` into `objects` until the import is complete.
async fn stage_all<O: ImmutableObjectStore>(
    git: &Path,
    journal: &Path,
    objects: &O,
    content: &ContentStore,
    options: &StageImportOptions<'_>,
) -> Result<wheat_git::StagedImportResult, StagedImportError> {
    loop {
        let progress = stage_import(git, journal, objects, content, None, options).await?;
        if progress.complete {
            return Ok(progress);
        }
    }
}

/// Every completed mapping of the journal, in pages of `page`.
fn completed(journal: &ImportJournal, page: usize) -> Vec<(Vec<u8>, NativeResult)> {
    let mut all = Vec::new();
    let mut after = None::<Vec<u8>>;
    loop {
        let next = journal.completed(after.as_deref(), page).unwrap();
        let Some((last, _)) = next.last() else {
            return all;
        };
        after = Some(last.clone());
        all.extend(next);
    }
}

fn mapping(
    git: &Path,
    journal: &Path,
    options: &StageImportOptions<'_>,
    commit: &[u8],
) -> Option<NativeResult> {
    open_journal(git, journal, options)
        .unwrap()
        .result(commit)
        .unwrap()
}

/// The journal's bound snapshot and work rows, read past its lock.
fn journal_rows(journal: &Path) -> (Vec<u8>, i64) {
    let connection = rusqlite::Connection::open(journal).unwrap();
    let snapshot = connection
        .query_row("SELECT source_snapshot FROM journal_identity", [], |row| {
            row.get(0)
        })
        .unwrap();
    let rows = connection
        .query_row("SELECT COUNT(*) FROM work", [], |row| row.get(0))
        .unwrap();
    (snapshot, rows)
}

#[tokio::test]
async fn fast_forward_rollover_stages_only_the_new_commits() {
    let source = repository();
    let network = Network::new();
    let journal = network.journal("import");
    let options = StageImportOptions::default();
    let history = (0..3)
        .map(|number| {
            commit(
                source.path(),
                &[("file", format!("{number}").as_bytes())],
                "next",
            )
        })
        .collect::<Vec<_>>();
    stage_all(
        source.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
    let before = history
        .iter()
        .map(|commit| mapping(source.path(), &journal, &options, commit).unwrap())
        .collect::<Vec<_>>();

    let next = commit(source.path(), &[("file", b"3")], "next");
    assert!(matches!(
        stage_import(
            source.path(),
            &journal,
            &network.objects,
            &network.content,
            None,
            &options
        )
        .await,
        Err(StagedImportError::Journal(JournalError::SnapshotMismatch))
    ));
    let rolled = stage_import_rollover(source.path(), &journal, &network.objects, &options)
        .await
        .unwrap();
    assert!(!rolled.unchanged);
    assert_eq!(
        (rolled.discovered, rolled.pruned, rolled.retained_completed),
        (1, 0, 3)
    );

    let progress = stage_import(
        source.path(),
        &journal,
        &network.objects,
        &network.content,
        Some(1),
        &options,
    )
    .await
    .unwrap();
    // One commit staged, and the import is complete: the ancestors were kept.
    assert!(progress.complete);
    assert_eq!(
        (progress.completed_commits, progress.pending_commits),
        (4, 0)
    );
    for (commit, before) in history.iter().zip(before) {
        assert_eq!(
            mapping(source.path(), &journal, &options, commit),
            Some(before)
        );
    }
    assert!(mapping(source.path(), &journal, &options, &next).is_some());
}

#[tokio::test]
async fn force_push_rollover_drops_the_abandoned_tip_and_keeps_shared_ancestors() {
    let source = repository();
    let network = Network::new();
    let journal = network.journal("import");
    let options = StageImportOptions::default();
    let root = commit(source.path(), &[("file", b"0")], "root");
    let shared = commit(source.path(), &[("file", b"1")], "shared");
    let abandoned = commit(source.path(), &[("file", b"2")], "abandoned");
    stage_all(
        source.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
    let shared_mapping = mapping(source.path(), &journal, &options, &shared).unwrap();
    let abandoned_mapping = mapping(source.path(), &journal, &options, &abandoned).unwrap();

    git(source.path(), &["reset", "-q", "--hard", "HEAD~1"]);
    let replacement = commit(source.path(), &[("file", b"2'")], "replacement");
    let rolled = stage_import_rollover(source.path(), &journal, &network.objects, &options)
        .await
        .unwrap();
    assert_eq!(
        (rolled.discovered, rolled.pruned, rolled.retained_completed),
        (1, 1, 2)
    );
    stage_all(
        source.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
    assert_eq!(mapping(source.path(), &journal, &options, &abandoned), None);
    assert!(mapping(source.path(), &journal, &options, &root).is_some());
    assert_eq!(
        mapping(source.path(), &journal, &options, &shared),
        Some(shared_mapping)
    );

    let heads = LocalPublicationStore::new(network.root.join("repository.head"));
    let head = finalize_import(
        source.path(),
        &journal,
        &network.objects,
        &network.content,
        &heads,
        "refs/heads/main",
        &options,
    )
    .await
    .unwrap();
    let reader = RepositoryReader::new(&network.objects, &network.content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    let state = reader.state(envelope.state).await.unwrap();
    let retained = RetainedSetStore::new(&network.objects);
    let revisions = state.retained_revisions;
    assert!(
        retained
            .contains(revisions, shared_mapping.revision_id.into())
            .await
            .unwrap()
    );
    assert!(
        !retained
            .contains(revisions, abandoned_mapping.revision_id.into())
            .await
            .unwrap()
    );
    let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
    assert_eq!(
        Some(labels.labels["main"].view),
        mapping(source.path(), &journal, &options, &replacement).map(|mapping| mapping.view_id)
    );
}

#[tokio::test]
async fn rollover_prunes_a_deleted_refs_own_commits() {
    let source = repository();
    let network = Network::new();
    let journal = network.journal("import");
    let options = StageImportOptions::default();
    let root = commit(source.path(), &[("file", b"0")], "root");
    git(source.path(), &["checkout", "-q", "-b", "feature"]);
    let feature = commit(source.path(), &[("feature", b"f")], "feature");
    git(source.path(), &["checkout", "-q", "main"]);
    commit(source.path(), &[("file", b"1")], "main");
    stage_all(
        source.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();

    git(source.path(), &["branch", "-q", "-D", "feature"]);
    let rolled = stage_import_rollover(source.path(), &journal, &network.objects, &options)
        .await
        .unwrap();
    assert_eq!(
        (rolled.discovered, rolled.pruned, rolled.retained_completed),
        (0, 1, 2)
    );
    assert_eq!(mapping(source.path(), &journal, &options, &feature), None);
    assert!(mapping(source.path(), &journal, &options, &root).is_some());
    let progress = stage_all(
        source.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
    assert_eq!(progress.completed_commits, 2);
}

#[tokio::test]
async fn rollover_is_a_no_op_when_refs_have_not_moved() {
    let source = repository();
    let network = Network::new();
    let journal = network.journal("import");
    let options = StageImportOptions::default();
    commit(source.path(), &[("file", b"0")], "root");
    stage_all(
        source.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
    let before = journal_rows(&journal);
    let rolled = stage_import_rollover(source.path(), &journal, &network.objects, &options)
        .await
        .unwrap();
    assert!(rolled.unchanged);
    assert_eq!(journal_rows(&journal), before);

    commit(source.path(), &[("file", b"1")], "next");
    assert!(
        !stage_import_rollover(source.path(), &journal, &network.objects, &options)
            .await
            .unwrap()
            .unchanged
    );
    let after = journal_rows(&journal);
    let again = stage_import_rollover(source.path(), &journal, &network.objects, &options)
        .await
        .unwrap();
    assert!(again.unchanged);
    assert_eq!(journal_rows(&journal), after);
}

/// A store that does not hold one object, though its backing store does.
struct HidingStore<'a> {
    inner: &'a PackedObjectStore,
    hidden: Mutex<Option<ObjectId>>,
}

impl<'a> HidingStore<'a> {
    fn new(inner: &'a PackedObjectStore) -> Self {
        Self {
            inner,
            hidden: Mutex::new(None),
        }
    }

    fn hide(&self, id: impl Into<ObjectId>) {
        *self.hidden.lock().unwrap() = Some(id.into());
    }

    fn hidden(&self, id: ObjectId) -> bool {
        *self.hidden.lock().unwrap() == Some(id)
    }
}

#[async_trait]
impl ImmutableObjectStore for HidingStore<'_> {
    async fn put_if_absent(&self, id: ObjectId, bytes: &[u8]) -> Result<(), ObjectStoreError> {
        self.inner.put_if_absent(id, bytes).await
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        if self.hidden(id) {
            return Err(ObjectStoreError::Missing(id));
        }
        self.inner.get(id).await
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        let mut present = self.inner.exists_many(ids).await?;
        for (id, present) in ids.iter().zip(&mut present) {
            *present &= !self.hidden(*id);
        }
        Ok(present)
    }
}

#[tokio::test]
async fn rollover_fails_closed_on_a_corrupt_journal_or_a_missing_object() {
    let source = repository();
    let network = Network::new();
    let journal = network.journal("import");
    let options = StageImportOptions::default();
    commit(source.path(), &[("file", b"0")], "root");
    let tip = commit(source.path(), &[("file", b"1")], "tip");
    stage_all(
        source.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
    let tip_mapping = mapping(source.path(), &journal, &options, &tip).unwrap();
    commit(source.path(), &[("file", b"2")], "moved");
    let pinned = journal_rows(&journal);

    // An object the journal names is gone.
    let store = HidingStore::new(&network.objects);
    store.hide(tip_mapping.view_id);
    let refused = stage_import_rollover(source.path(), &journal, &store, &options).await;
    assert!(
        matches!(refused, Err(StagedImportError::InvalidMapping(..))),
        "{refused:?}"
    );
    assert_eq!(journal_rows(&journal), pinned);

    // The journal has lost the parent Git records for a commit.
    let connection = rusqlite::Connection::open(&journal).unwrap();
    connection
        .execute("DELETE FROM work_parent WHERE oid = ?1", [&tip])
        .unwrap();
    drop(connection);
    let refused = stage_import_rollover(source.path(), &journal, &network.objects, &options).await;
    assert!(
        matches!(refused, Err(StagedImportError::InvalidMapping(..))),
        "{refused:?}"
    );
    assert_eq!(journal_rows(&journal), pinned);
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn pointer(object: &[u8]) -> Vec<u8> {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        hex::encode(sha256(object)),
        object.len()
    )
    .into_bytes()
}

/// An LFS store in memory that counts what it is asked for.
#[derive(Default)]
struct LfsStore {
    objects: HashMap<[u8; 32], Vec<u8>>,
    asked: Mutex<HashMap<[u8; 32], usize>>,
}

impl LfsStore {
    fn with(objects: &[&[u8]]) -> Self {
        Self {
            objects: objects
                .iter()
                .map(|object| (sha256(object), object.to_vec()))
                .collect(),
            asked: Mutex::default(),
        }
    }

    fn asked(&self, object: &[u8]) -> usize {
        self.asked
            .lock()
            .unwrap()
            .get(&sha256(object))
            .copied()
            .unwrap_or(0)
    }

    fn asked_total(&self) -> usize {
        self.asked.lock().unwrap().values().sum()
    }
}

impl BlobResolver for LfsStore {
    fn resolve<'r>(
        &'r self,
        request: &LfsRequest<'_>,
    ) -> Result<ResolvedBlob<'r>, BlobResolverError> {
        *self
            .asked
            .lock()
            .unwrap()
            .entry(request.pointer.oid)
            .or_default() += 1;
        Ok(match self.objects.get(&request.pointer.oid) {
            Some(bytes) => ResolvedBlob::Stream(Box::new(std::io::Cursor::new(bytes.clone()))),
            None => ResolvedBlob::Missing,
        })
    }
}

fn expanding(store: &LfsStore, allow_missing: bool) -> StageImportOptions<'_> {
    StageImportOptions {
        blob_resolver: Some(store),
        allow_missing_lfs_pointers: allow_missing,
        ..StageImportOptions::default()
    }
}

const PRESENT: &[u8] = b"an object the LFS store holds";
const LOST: &[u8] = b"an object no LFS store holds";
const FRESH: &[u8] = b"an object only the fork names";

/// An upstream whose first commit points at an object its store holds and one it does
/// not, imported keeping the pointer it cannot expand.
struct Upstream {
    git: tempfile::TempDir,
    root: Vec<u8>,
    tip: Vec<u8>,
}

impl Upstream {
    async fn import(network: &Network, store: &LfsStore) -> Self {
        let git = repository();
        let root = commit(
            git.path(),
            &[
                ("present.bin", &pointer(PRESENT)),
                ("lost.bin", &pointer(LOST)),
                ("readme", b"upstream\n"),
            ],
            "pointers",
        );
        let tip = commit(git.path(), &[("readme", b"upstream, edited\n")], "edit");
        stage_all(
            git.path(),
            &network.journal("upstream"),
            &network.objects,
            &network.content,
            &expanding(store, true),
        )
        .await
        .unwrap();
        Self { git, root, tip }
    }

    fn mappings(&self, network: &Network, store: &LfsStore) -> Vec<(Vec<u8>, NativeResult)> {
        let journal = open_journal(
            self.git.path(),
            network.journal("upstream"),
            &expanding(store, true),
        )
        .unwrap();
        completed(&journal, 1)
    }
}

#[tokio::test]
async fn completed_mappings_page_by_source_id() {
    let network = Network::new();
    let store = LfsStore::with(&[PRESENT]);
    let upstream = Upstream::import(&network, &store).await;
    let journal = open_journal(
        upstream.git.path(),
        network.journal("upstream"),
        &expanding(&store, true),
    )
    .unwrap();
    let whole = journal.completed(None, 100).unwrap();
    assert_eq!(whole.len(), 2);
    assert!(whole.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert_eq!(completed(&journal, 1), whole);
    let mut ids = vec![upstream.root.clone(), upstream.tip.clone()];
    ids.sort();
    assert_eq!(
        whole.into_iter().map(|(oid, _)| oid).collect::<Vec<_>>(),
        ids
    );
}

#[tokio::test]
async fn a_seeded_fork_stages_none_of_its_upstreams_commits() {
    let network = Network::new();
    let upstream_store = LfsStore::with(&[PRESENT]);
    let upstream = Upstream::import(&network, &upstream_store).await;
    let mappings = upstream.mappings(&network, &upstream_store);
    let fork = fork_of(upstream.git.path());
    let fork_store = LfsStore::with(&[PRESENT]);
    let options = expanding(&fork_store, true);
    let journal = network.journal("fork");
    let summary = open_journal(fork.path(), &journal, &options)
        .unwrap()
        .seed_completed(fork.path(), &network.objects, &network.content, &mappings)
        .await
        .unwrap();
    assert_eq!((summary.seeded, summary.unfinished), (2, 0));

    let progress = stage_all(
        fork.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
    assert_eq!(progress.completed_commits, 2);
    assert_eq!(fork_store.asked_total(), 0);
    for (commit, upstream) in &mappings {
        assert_eq!(
            mapping(fork.path(), &journal, &options, commit),
            Some(*upstream)
        );
    }
}

#[tokio::test]
async fn a_fork_with_another_lfs_policy_inherits_its_upstreams_exact_mappings() {
    let network = Network::new();
    let upstream_store = LfsStore::with(&[PRESENT]);
    let upstream = Upstream::import(&network, &upstream_store).await;
    let mappings = upstream.mappings(&network, &upstream_store);

    // The fork refuses a pointer it cannot expand, where the upstream kept it.
    let fork = fork_of(upstream.git.path());
    let fresh = commit(
        fork.path(),
        &[
            ("lost.bin", &pointer(FRESH)),
            ("present.bin", b"plain now\n"),
        ],
        "fork",
    );
    let fork_store = LfsStore::with(&[PRESENT, FRESH]);
    let options = expanding(&fork_store, false);
    let journal = network.journal("fork");
    open_journal(fork.path(), &journal, &options)
        .unwrap()
        .seed_completed(fork.path(), &network.objects, &network.content, &mappings)
        .await
        .unwrap();
    stage_all(
        fork.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
    for (commit, upstream) in &mappings {
        assert_eq!(
            mapping(fork.path(), &journal, &options, commit),
            Some(*upstream)
        );
    }
    // The fork's own commit took both before-sides from the upstream's view: the
    // kept pointer and the expanded object, neither asked for again.
    assert_eq!(fork_store.asked(LOST), 0);
    assert_eq!(fork_store.asked(PRESENT), 0);
    assert_eq!(fork_store.asked(FRESH), 1);

    let head = finalize_into_network(
        fork.path(),
        &journal,
        &network.objects,
        &network.content,
        "refs/heads/main",
        &options,
    )
    .await
    .unwrap();
    let reader = RepositoryReader::new(&network.objects, &network.content);
    reader.validate_envelope(head.envelope).await.unwrap();
    let view = reader
        .view(
            mapping(fork.path(), &journal, &options, &fresh)
                .unwrap()
                .view_id,
        )
        .await
        .unwrap();
    let values = wheat_store::MerkleTreeStore::new(&network.objects)
        .lookup_many(view.tree, &["lost.bin", "present.bin"])
        .await
        .unwrap();
    assert_eq!(
        values[0].map(|value| value.content),
        Some(VerifiedContent::new(FRESH.to_vec()).id())
    );
    assert_eq!(
        values[1].map(|value| (value.content, value.kind)),
        Some((
            VerifiedContent::new(b"plain now\n".to_vec()).id(),
            FileKind::Regular
        ))
    );
}

#[tokio::test]
async fn seeding_fails_closed_on_a_missing_object() {
    let network = Network::new();
    let store = LfsStore::with(&[PRESENT]);
    let upstream = Upstream::import(&network, &store).await;
    let mappings = upstream.mappings(&network, &store);
    let fork = fork_of(upstream.git.path());
    let journal_path = network.journal("fork");
    let hiding = HidingStore::new(&network.objects);
    hiding.hide(mappings[1].1.revision_id);
    let mut journal = open_journal(fork.path(), &journal_path, &expanding(&store, true)).unwrap();
    assert!(matches!(
        journal
            .seed_completed(fork.path(), &hiding, &network.content, &mappings)
            .await,
        Err(StagedImportError::InvalidMapping(..))
    ));
    // Nothing of the call was kept, the mapping before the missing one included.
    assert_eq!(journal.completed(None, 10).unwrap(), Vec::new());
    assert_eq!(journal.unfinished_seeds().unwrap(), 0);
    assert!(!journal.is_seeded().unwrap());
}

#[tokio::test]
async fn a_mapping_seeded_before_its_parent_waits_for_it() {
    let network = Network::new();
    let store = LfsStore::with(&[PRESENT]);
    let upstream = Upstream::import(&network, &store).await;
    let fork = fork_of(upstream.git.path());
    let options = expanding(&store, true);
    let journal_path = network.journal("fork");
    let upstream_journal =
        open_journal(upstream.git.path(), network.journal("upstream"), &options).unwrap();
    let root = upstream_journal.result(&upstream.root).unwrap().unwrap();
    let tip = upstream_journal.result(&upstream.tip).unwrap().unwrap();
    drop(upstream_journal);

    let mut journal = open_journal(fork.path(), &journal_path, &options).unwrap();
    let summary = journal
        .seed_completed(
            fork.path(),
            &network.objects,
            &network.content,
            &[(upstream.tip.clone(), tip)],
        )
        .await
        .unwrap();
    assert_eq!((summary.seeded, summary.unfinished), (1, 1));
    drop(journal);
    assert!(matches!(
        stage_import(
            fork.path(),
            &journal_path,
            &network.objects,
            &network.content,
            None,
            &options
        )
        .await,
        Err(StagedImportError::UnfinishedSeed { unfinished: 1 })
    ));

    // A root seeded with another view than the one the tip builds on is refused.
    let mut journal = open_journal(fork.path(), &journal_path, &options).unwrap();
    let wrong = NativeResult {
        view_id: tip.view_id,
        ..root
    };
    assert!(
        journal
            .seed_completed(
                fork.path(),
                &network.objects,
                &network.content,
                &[(upstream.root.clone(), wrong)],
            )
            .await
            .is_err()
    );
    let summary = journal
        .seed_completed(
            fork.path(),
            &network.objects,
            &network.content,
            &[(upstream.root.clone(), root)],
        )
        .await
        .unwrap();
    assert_eq!((summary.seeded, summary.unfinished), (1, 0));
    drop(journal);
    stage_all(
        fork.path(),
        &journal_path,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_fork_finalized_into_its_upstreams_network_leaves_the_upstream_head() {
    let network = Network::new();
    let store = LfsStore::with(&[PRESENT]);
    let upstream = Upstream::import(&network, &store).await;
    let options = expanding(&store, true);
    let upstream_heads = LocalPublicationStore::new(network.root.join("upstream.head"));
    let upstream_head = finalize_import(
        upstream.git.path(),
        network.journal("upstream"),
        &network.objects,
        &network.content,
        &upstream_heads,
        "refs/heads/main",
        &options,
    )
    .await
    .unwrap();

    let mappings = upstream.mappings(&network, &store);
    let fork = fork_of(upstream.git.path());
    let fork_tip = commit(fork.path(), &[("readme", b"the fork diverges\n")], "fork");
    let journal = network.journal("fork");
    open_journal(fork.path(), &journal, &options)
        .unwrap()
        .seed_completed(fork.path(), &network.objects, &network.content, &mappings)
        .await
        .unwrap();
    stage_all(
        fork.path(),
        &journal,
        &network.objects,
        &network.content,
        &options,
    )
    .await
    .unwrap();
    let fork_head = finalize_into_network(
        fork.path(),
        &journal,
        &network.objects,
        &network.content,
        "refs/heads/main",
        &options,
    )
    .await
    .unwrap();
    assert_eq!(fork_head.generation, 0);
    assert_ne!(fork_head.envelope, upstream_head.envelope);
    assert_eq!(upstream_heads.read().unwrap(), upstream_head);

    let reader = RepositoryReader::new(&network.objects, &network.content);
    let retained = RetainedSetStore::new(&network.objects);
    let shared = mappings
        .iter()
        .find(|(commit, _)| *commit == upstream.tip)
        .unwrap()
        .1;
    let mut label_views = Vec::new();
    for head in [upstream_head.envelope, fork_head.envelope] {
        let envelope = reader.validate_envelope(head).await.unwrap();
        let state = reader.state(envelope.state).await.unwrap();
        // The history both share is the same objects in both states.
        assert!(
            retained
                .contains(state.retained_views, shared.view_id.into())
                .await
                .unwrap()
        );
        assert!(
            retained
                .contains(state.retained_revisions, shared.revision_id.into())
                .await
                .unwrap()
        );
        let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
        label_views.push(labels.labels["main"].view);
    }
    assert_eq!(label_views[0], shared.view_id);
    assert_eq!(
        Some(label_views[1]),
        mapping(fork.path(), &journal, &options, &fork_tip).map(|mapping| mapping.view_id)
    );
}
