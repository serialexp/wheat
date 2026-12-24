//! Every way the store publishes a repository head, over every shape its backing
//! can have: what is settled publishes, and nothing else moves a head.

use std::{collections::BTreeSet, error::Error};

use futures::executor::block_on;
use wheat_core::{
    ChangeId, ChangeProposal, EditOperation, EditRecord, EditTransition, FileKind, FileValue,
    Repository, RevisionEdits, RevisionId, RevisionMetadata, Tree, ViewId, ViewLabelManifestRecord,
};

use super::*;
use crate::{
    Arrival, BatchObjectStore, NativeSnapshot, PersistedRepositoryMutator, PublicationError,
    RemotePackedStore, RepositoryPublisher, RepositoryRewriter, SnapshotLimits,
    SquashRewriteRequest, export_snapshot, finalize_mutation_publication,
    finalize_repository_rewrite, prepare_mutation_publication,
    publication_fault::{capture, capture_named},
    restore_snapshot,
};

const FIRST: &[u8] = b"the file as the repository starts";
const EDITED: &[u8] = b"the file as the change leaves it";
const CHANGE: [u8; 16] = [7; 16];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Route {
    FirstHead,
    Restore,
    Envelope,
    Mutation,
    TwoPhase,
    Rewrite,
    /// `wheat clone`: a head and all it needs came from a remote.
    Clone,
    /// `wheat fetch`: what a remote added to the head this store has.
    Fetch,
    /// `wheat fetch --force`: the same, trusting nothing about the head it replaces.
    ForcedFetch,
    /// The server's publish and a client's join: checked where it was staged, then
    /// only its structure again where it was stored.
    Joined,
    /// A Git import into a network, whose caller names the head it validated.
    NetworkImport,
}

const ROUTES: [Route; 11] = [
    Route::FirstHead,
    Route::Restore,
    Route::Envelope,
    Route::Mutation,
    Route::TwoPhase,
    Route::Rewrite,
    Route::Clone,
    Route::Fetch,
    Route::ForcedFetch,
    Route::Joined,
    Route::NetworkImport,
];

type RouteResult = Result<RepositoryHead, Box<dyn Error>>;

/// What a route starts from, already durable in the store it will publish in.
struct Case {
    route: Route,
    old: Option<RepositoryHead>,
    base: ViewId,
    /// The change a rewrite collapses.
    change: Option<(RevisionId, ViewId)>,
    snapshot: Option<NativeSnapshot>,
}

fn file(bytes: &[u8]) -> FileValue {
    FileValue {
        content: ContentId::of(bytes),
        kind: FileKind::Regular,
    }
}

fn repository() -> Repository {
    Repository::new(Tree::from([("file".to_owned(), file(FIRST))]))
}

fn proposal() -> ChangeProposal {
    let edit = EditRecord::new(
        "file",
        EditOperation::ExactFile {
            expected: Some(file(FIRST)),
            replacement: Some(file(EDITED)),
        },
    )
    .unwrap();
    let id = edit.id();
    ChangeProposal {
        id: ChangeId::from_bytes(CHANGE),
        metadata: Default::default(),
        dependencies: BTreeSet::new(),
        revision_metadata: Default::default(),
        edits: RevisionEdits {
            edits: [(id, edit)].into(),
            transition: EditTransition {
                added: [id].into(),
                ..Default::default()
            },
        },
    }
}

impl Case {
    /// Publishes what `route` builds on. `seal` settles what a buffering store holds.
    async fn new<O: ImmutableObjectStore>(
        route: Route,
        objects: &O,
        content: &ContentStore,
        heads: &LocalPublicationStore,
        seal: impl AsyncFn(),
    ) -> Self {
        let repository = repository();
        let mut case = Self {
            route,
            old: None,
            base: repository.base_view().id,
            change: None,
            snapshot: None,
        };
        match route {
            Route::FirstHead | Route::Clone | Route::NetworkImport => return case,
            Route::Restore => {
                let source = tempfile::tempdir().unwrap();
                let objects = LooseObjectStore::new(source.path().join("objects"));
                let content = ContentStore::new(source.path().join("content"));
                let heads = LocalPublicationStore::new(source.path().join("head"));
                content.put(FIRST).unwrap();
                RepositoryPublisher::new(&objects, &content, &heads)
                    .initialize(&repository)
                    .await
                    .unwrap();
                case.snapshot = Some(
                    export_snapshot(&objects, &content, &heads, SnapshotLimits::default())
                        .await
                        .unwrap(),
                );
                return case;
            }
            _ => (),
        }
        content.put(FIRST).unwrap();
        let publisher = RepositoryPublisher::new(objects, content, heads);
        let state = publisher.prepare(&repository).await.unwrap().state.id;
        let labels = ViewLabelManifestRecord {
            labels: Default::default(),
        };
        let envelope = publisher.stage_envelope(state, &labels).await.unwrap();
        seal().await;
        let mut head = publisher.initialize_envelope(envelope).await.unwrap();
        if route == Route::Rewrite {
            content.put(EDITED).unwrap();
            let (mutation, outcome) = PersistedRepositoryMutator::new(objects, content, heads)
                .create(head, case.base, case.base, proposal())
                .await
                .unwrap();
            let prepared = prepare_mutation_publication(objects, content, heads, mutation)
                .await
                .unwrap();
            seal().await;
            head = finalize_mutation_publication(prepared).await.unwrap();
            case.change = Some((outcome.revision_id, outcome.resulting_view));
        }
        case.old = Some(head);
        case
    }

    /// Takes the route from its first write to its head, settling nothing on the way
    /// that the route does not settle itself. Taking it again writes the same records.
    async fn run<O: ImmutableObjectStore>(
        &self,
        objects: &O,
        content: &ContentStore,
        heads: &LocalPublicationStore,
    ) -> RouteResult {
        let publisher = RepositoryPublisher::new(objects, content, heads);
        let mutator = PersistedRepositoryMutator::new(objects, content, heads);
        let mutation = async |head| {
            content.put(EDITED)?;
            let (mutation, _) = mutator
                .create(head, self.base, self.base, proposal())
                .await?;
            Ok::<_, Box<dyn Error>>(mutation)
        };
        let old = self.old.ok_or("the route starts from no head");
        let edited = async |head| {
            let mutation = mutation(head).await?;
            let labels = ViewLabelManifestRecord::new([("main", mutation.resulting_view())])?;
            let envelope = publisher.stage_envelope(mutation.state(), &labels).await?;
            Ok::<_, Box<dyn Error>>(envelope)
        };
        let started = async || {
            content.put(FIRST)?;
            let state = publisher.prepare(&repository()).await?.state.id;
            let labels = ViewLabelManifestRecord {
                labels: Default::default(),
            };
            let envelope = publisher.stage_envelope(state, &labels).await?;
            Ok::<_, Box<dyn Error>>(RepositoryHead::initial(envelope))
        };
        let reader = RepositoryReader::new(objects, content);
        Ok(match self.route {
            Route::FirstHead => {
                content.put(FIRST)?;
                publisher.initialize(&repository()).await?
            }
            Route::Restore => {
                let snapshot = self.snapshot.as_ref().unwrap();
                let limits = SnapshotLimits::default();
                restore_snapshot(snapshot, objects, content, heads, limits).await?
            }
            Route::Envelope => {
                let envelope = edited(old?).await?;
                publisher.publish_envelope(old?, envelope).await?
            }
            Route::Clone => {
                let head = started().await?;
                reader
                    .validate_admitted_arrival(head.envelope, Arrival::Bootstrap)
                    .await?;
                heads.initialize(head)?;
                head
            }
            Route::NetworkImport => {
                let head = started().await?;
                reader
                    .validate_durable_envelope(head.envelope, |_| {})
                    .await?;
                heads.initialize(head)?;
                head
            }
            Route::Fetch | Route::ForcedFetch | Route::Joined => {
                let old = old?;
                let head = old.next(edited(old).await?)?;
                let extends = Arrival::Extends(old.envelope);
                match self.route {
                    Route::Fetch => {
                        reader
                            .validate_admitted_arrival(head.envelope, extends)
                            .await?;
                    }
                    Route::ForcedFetch => {
                        reader
                            .validate_admitted_arrival(head.envelope, Arrival::Forced)
                            .await?;
                    }
                    _ => {
                        reader.validate_arrival(head.envelope, extends).await?;
                        reader
                            .require_admitted_structure(old.envelope, head.envelope)
                            .await?;
                    }
                }
                heads.compare_and_advance(old, head)?;
                head
            }
            Route::Mutation => mutator.publish(mutation(old?).await?).await?,
            Route::TwoPhase => {
                let mutation = mutation(old?).await?;
                let prepared =
                    prepare_mutation_publication(objects, content, heads, mutation).await?;
                finalize_mutation_publication(prepared).await?
            }
            Route::Rewrite => {
                let (revision, view) = self.change.unwrap();
                let change = ChangeId::from_bytes(CHANGE);
                let metadata = RevisionMetadata {
                    message: "squashed".into(),
                    ..Default::default()
                };
                let request = SquashRewriteRequest {
                    expected_revisions: [(change, revision)].into(),
                    retained_predecessors: [(change, None)].into(),
                    revision_metadata: [(change, metadata)].into(),
                    authority_roots: [self.base].into(),
                    authority_view_sets: BTreeSet::new(),
                    authority_revision_sets: BTreeSet::new(),
                };
                let prepared = RepositoryRewriter::new(objects, content, heads)
                    .prepare_squash(old?, self.base, view, request)
                    .await?
                    .ok_or("nothing to squash")?;
                finalize_repository_rewrite(prepared).await?
            }
        })
    }

    fn assert_unmoved(&self, heads: &LocalPublicationStore, what: &str) {
        assert_eq!(self.head(heads), self.old, "{:?}: {what}", self.route);
    }

    fn head(&self, heads: &LocalPublicationStore) -> Option<RepositoryHead> {
        match heads.read() {
            Ok(head) => Some(head),
            Err(PublicationError::Missing) => None,
            Err(error) => panic!("{:?}: read the head: {error}", self.route),
        }
    }

    fn assert_refused(&self, result: RouteResult, heads: &LocalPublicationStore, what: &str) {
        assert!(result.is_err(), "{:?} published {what}", self.route);
        self.assert_unmoved(heads, what);
    }

    async fn assert_published<O: ImmutableObjectStore>(
        &self,
        result: RouteResult,
        objects: &O,
        content: &ContentStore,
        heads: &LocalPublicationStore,
        what: &str,
    ) {
        let head = result.unwrap_or_else(|error| panic!("{:?} over {what}: {error}", self.route));
        assert_eq!(heads.read().unwrap(), head);
        assert_ne!(Some(head), self.old);
        RepositoryReader::new(objects, content)
            .validate_envelope(head.envelope)
            .await
            .unwrap();
    }

    /// Stores everything the route publishes, by taking it to a head of its own.
    async fn store_ahead<O: ImmutableObjectStore>(&self, objects: &O, content: &ContentStore) {
        let scratch = tempfile::tempdir().unwrap();
        let heads = LocalPublicationStore::new(scratch.path().join("head"));
        if let Some(old) = self.old {
            heads.initialize(old).unwrap();
        }
        self.run(objects, content, &heads).await.unwrap();
    }
}

/// A packed store with what `route` builds on, whose payloads of `threshold` bytes
/// and more are loose.
struct PackedCase {
    dir: tempfile::TempDir,
    store: PackedObjectStore,
    heads: LocalPublicationStore,
    case: Case,
}

impl PackedCase {
    fn new(route: Route, threshold: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store =
            PackedObjectStore::create_with_loose_threshold(dir.path().join("store"), threshold)
                .unwrap();
        let heads = LocalPublicationStore::new(dir.path().join("head"));
        let case = block_on(Case::new(
            route,
            &store,
            &store.content_store(),
            &heads,
            async || (),
        ));
        Self {
            dir,
            store,
            heads,
            case,
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("store")
    }

    fn run(&self) -> RouteResult {
        let content = self.store.content_store();
        block_on(self.case.run(&self.store, &content, &self.heads))
    }

    fn assert_publishes(&self, what: &str) {
        let content = self.store.content_store();
        block_on(
            self.case
                .assert_published(self.run(), &self.store, &content, &self.heads, what),
        );
    }

    fn store_ahead(&self) {
        block_on(
            self.case
                .store_ahead(&self.store, &self.store.content_store()),
        );
    }

    /// Every object and content the current head reaches, each read and checked.
    fn reachable(&self) -> Result<BTreeSet<[u8; 32]>, Box<dyn Error>> {
        let content = self.store.content_store();
        let limits = SnapshotLimits::default();
        let snapshot = block_on(export_snapshot(&self.store, &content, &self.heads, limits))?;
        let objects = snapshot.manifest.objects.iter();
        let contents = snapshot.manifest.contents.iter();
        Ok(objects
            .map(|entry| *entry.id.as_bytes())
            .chain(contents.map(|entry| *entry.id.as_bytes()))
            .collect())
    }

    /// Checks that nothing `head`, the current one, reaches is pending, and that all of
    /// it still validates and reads with the files of the pending records gone. Returns
    /// whether there were any.
    fn assert_reaches_nothing_pending(&self, head: RepositoryHead, what: &str) -> bool {
        let pending = self.store.catalog().unwrap().pending_loose().unwrap();
        if pending.is_empty() {
            return false;
        }
        let reachable = self.reachable().unwrap();
        let aside = self.dir.path().join("aside");
        fs::create_dir(&aside).unwrap();
        let mut moved = Vec::new();
        for (kind, id) in pending {
            let name = hex::encode(id);
            assert!(!reachable.contains(&id), "{what}: the head reaches {name}");
            let path = self.store.engine.loose.path(kind, &id);
            // An intent whose file was never written has nothing to take away.
            if path.exists() {
                let away = aside.join(name);
                fs::rename(&path, &away).unwrap();
                moved.push((away, path));
            }
        }
        let content = self.store.content_store();
        block_on(RepositoryReader::new(&self.store, &content).validate_envelope(head.envelope))
            .unwrap_or_else(|error| panic!("{what}: {error}"));
        assert_eq!(self.reachable().unwrap(), reachable, "{what}");
        for (away, path) in moved {
            fs::rename(away, path).unwrap();
        }
        true
    }

    /// Closes the store and opens it again with `open`.
    fn reopen(self, open: impl FnOnce(&Path) -> PackedObjectStore) -> Self {
        let root = self.root();
        self.store.close().unwrap();
        Self {
            store: open(&root),
            ..self
        }
    }
}

const PACKED: usize = DEFAULT_LOOSE_THRESHOLD;
const LOOSE: usize = 0;

#[test]
fn every_route_publishes_from_every_settled_shape() {
    for route in ROUTES {
        let dir = tempfile::tempdir().unwrap();
        let objects = LooseObjectStore::new(dir.path().join("objects"));
        let content = ContentStore::new(dir.path().join("content"));
        let heads = LocalPublicationStore::new(dir.path().join("head"));
        block_on(async {
            let case = Case::new(route, &objects, &content, &heads, async || ()).await;
            let result = case.run(&objects, &content, &heads).await;
            case.assert_published(result, &objects, &content, &heads, "loose files")
                .await;
        });

        PackedCase::new(route, PACKED).assert_publishes("the active segment");
        PackedCase::new(route, LOOSE).assert_publishes("settled loose files");

        // All of it, the predecessor included, in a segment nothing has read yet.
        let cold = PackedCase::new(route, PACKED);
        cold.store_ahead();
        cold.store.catalog().unwrap().test_seal_active().unwrap();
        let cold = cold.reopen(|root| PackedObjectStore::open(root).unwrap());
        assert_eq!(
            cold.store.catalog().unwrap().test_sealed_authentications(),
            0
        );
        cold.assert_publishes("a cold sealed segment");
    }
}

#[test]
fn no_route_publishes_from_a_damaged_cold_segment() {
    for route in ROUTES {
        let cold = PackedCase::new(route, PACKED);
        cold.store_ahead();
        cold.store.catalog().unwrap().test_seal_active().unwrap();
        let cold = cold.reopen(|root| {
            for entry in fs::read_dir(root.join("packed").join("segments")).unwrap() {
                let path = entry.unwrap().path();
                let mut bytes = fs::read(&path).unwrap();
                let middle = bytes.len() / 2;
                bytes[middle] ^= 1;
                fs::write(&path, bytes).unwrap();
            }
            PackedObjectStore::open(root).unwrap()
        });
        cold.case
            .assert_refused(cold.run(), &cold.heads, "a damaged cold segment");
    }
}

#[test]
fn no_route_publishes_from_a_deferred_packed_store() {
    const SETTLE: &str = if cfg!(target_os = "macos") {
        "durability.fsync"
    } else {
        "durability.stage-filesystem-sync"
    };
    for route in ROUTES {
        let deferred = PackedCase::new(route, PACKED)
            .reopen(|root| PackedObjectStore::open_deferred(root).unwrap());
        deferred
            .case
            .assert_refused(deferred.run(), &deferred.heads, "a deferred store");
        let settled = deferred.reopen(|root| {
            let (refused, sites) = capture_named(SETTLE, || PackedObjectStore::open(root));
            assert!(refused.is_err(), "{route:?}: {sites:?}");
            PackedObjectStore::open(root).unwrap()
        });
        settled.assert_publishes("what reopening settled");
    }
}

#[test]
fn no_route_publishes_from_deferred_loose_files() {
    const SYNC: &str = "durability.file-sync";
    for route in ROUTES {
        // Each half deferred in its turn: the structure, then the content.
        for deferred_objects in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let open = |durable_objects: bool, durable_content: bool| {
                let mode = |durable| match durable {
                    true => Durability::Durable,
                    false => Durability::Deferred,
                };
                (
                    LooseObjectStore::with_durability(
                        dir.path().join("objects"),
                        mode(durable_objects),
                    ),
                    ContentStore::with_durability(
                        dir.path().join("content"),
                        mode(durable_content),
                    ),
                )
            };
            let heads = LocalPublicationStore::new(dir.path().join("head"));
            let (objects, content) = open(true, true);
            let case = block_on(Case::new(route, &objects, &content, &heads, async || ()));

            let (objects, content) = open(!deferred_objects, deferred_objects);
            if deferred_objects {
                let result = block_on(case.run(&objects, &content, &heads));
                case.assert_refused(result, &heads, "deferred loose structure");
            }
            // Durable handles over what a deferred one may have left, which only a
            // sync that works makes theirs to publish.
            let (objects, _) = open(true, true);
            let (result, sites) =
                capture_named(SYNC, || block_on(case.run(&objects, &content, &heads)));
            assert!(sites.contains(&SYNC), "{route:?}: {sites:?}");
            case.assert_refused(result, &heads, "loose files whose sync failed");
            block_on(async {
                let result = case.run(&objects, &content, &heads).await;
                case.assert_published(result, &objects, &content, &heads, "synced loose files")
                    .await;
            });
        }
    }
}

/// Fails each barrier of `route` in turn. The attempt fails; while the handle has
/// files pending, or a locator that no longer answers for them, no later attempt
/// through it moves the head to one that reaches them; and the store recovered from it
/// publishes.
///
/// On macOS a handle with files pending publishes nothing at all. Elsewhere it may
/// publish a head from which no pending record can be reached: a rewrite, for one,
/// writes an empty content set in passing that its result does not use.
fn fail_each_barrier(route: Route) {
    const BARRIER: &str = if cfg!(target_os = "macos") {
        "durability.device-flush"
    } else {
        "durability.directory-sync"
    };
    let clean = PackedCase::new(route, LOOSE);
    let (result, sites) = capture(None, || clean.run());
    result.unwrap();
    let barriers: Vec<_> = (0..sites.len())
        .filter(|&site| sites[site] == BARRIER)
        .collect();
    assert!(!barriers.is_empty(), "{route:?}: {sites:?}");

    let mut unsettled = 0;
    let mut published_over_pending = 0;
    for barrier in barriers {
        let faulted = PackedCase::new(route, LOOSE);
        // None once a failed sync has closed the locator to this handle.
        let pending_files = || {
            let catalog = faulted.store.catalog().unwrap();
            catalog.pending_loose().ok().map(|files| files.len())
        };
        let (result, observed) = capture(Some(barrier), || faulted.run());
        assert_eq!(observed.get(barrier), Some(&BARRIER));
        assert!(result.is_err(), "{route:?} ignored barrier {barrier}");
        let left = pending_files();
        unsettled += usize::from(left != Some(0));
        if faulted.case.head(&faulted.heads) == faulted.case.old {
            let retried = faulted.run();
            let may_publish = match left {
                Some(0) => true,
                Some(_) => cfg!(not(target_os = "macos")),
                None => false,
            };
            assert!(
                may_publish || retried.is_err(),
                "{route:?} published over {left:?} pending files after barrier {barrier}"
            );
        }
        let head = faulted.case.head(&faulted.heads);
        if head != faulted.case.old {
            let what = format!("{route:?} after barrier {barrier}");
            if cfg!(target_os = "macos") {
                assert_eq!(pending_files(), Some(0), "{what}");
            }
            published_over_pending +=
                usize::from(faulted.assert_reaches_nothing_pending(head.unwrap(), &what));
        }

        let PackedCase {
            dir,
            store,
            heads,
            case,
        } = faulted;
        let _ = store.close();
        let store = PackedObjectStore::open(dir.path().join("store")).unwrap();
        let reopened = PackedCase {
            dir,
            store,
            heads,
            case,
        };
        if reopened.case.head(&reopened.heads) == reopened.case.old {
            reopened.assert_publishes("a recovered store");
        }
    }
    assert!(unsettled > 0, "{route:?}: every barrier was made good");
    // The rewrite's unused content set is what lets the checks above see a head move
    // past a pending record at all.
    if cfg!(not(target_os = "macos")) && matches!(route, Route::Rewrite) {
        assert!(
            published_over_pending > 0,
            "{route:?} never published over a pending record"
        );
    }
}

#[test]
fn a_first_head_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::FirstHead);
}

#[test]
fn a_restore_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::Restore);
}

#[test]
fn an_envelope_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::Envelope);
}

#[test]
fn a_mutation_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::Mutation);
}

#[test]
fn a_two_phase_mutation_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::TwoPhase);
}

#[test]
fn a_rewrite_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::Rewrite);
}

#[test]
fn a_clone_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::Clone);
}

#[test]
fn a_fetch_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::Fetch);
}

#[test]
fn a_forced_fetch_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::ForcedFetch);
}

#[test]
fn a_joined_publish_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::Joined);
}

#[test]
fn a_network_import_never_names_what_a_failed_barrier_left_pending() {
    fail_each_barrier(Route::NetworkImport);
}

#[tokio::test]
async fn no_route_publishes_what_a_batch_still_buffers() {
    for route in ROUTES {
        let dir = tempfile::tempdir().unwrap();
        let durable = LooseObjectStore::new(dir.path().join("objects"));
        let content = ContentStore::new(dir.path().join("content"));
        let heads = LocalPublicationStore::new(dir.path().join("head"));
        let batch = BatchObjectStore::new(&durable, 4096, 4 * 1024 * 1024);
        let flush = async || batch.flush().await.unwrap();
        let case = Case::new(route, &batch, &content, &heads, &flush).await;
        let result = case.run(&batch, &content, &heads).await;
        case.assert_refused(result, &heads, "a buffer");
        flush().await;
        if route == Route::Clone {
            // Checking a whole history stores the empty sets it starts from, and a
            // clone reads them back as admitted, so over a buffer it is refused
            // until they are flushed too. `wheat clone` checks the store beneath.
            let result = case.run(&batch, &content, &heads).await;
            case.assert_refused(result, &heads, "empty sets still in a buffer");
            flush().await;
        }
        let result = case.run(&batch, &content, &heads).await;
        // A direct publication stages its envelope and moves the head in one call,
        // so over a buffer it needs that envelope flushed by the attempt before.
        case.assert_published(result, &durable, &content, &heads, "a flushed buffer")
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_route_publishes_what_a_remote_store_has_not_sealed() {
    for route in ROUTES {
        let store = RemotePackedStore::test_in_memory().await;
        let content = store.content_store();
        let dir = tempfile::tempdir().unwrap();
        let heads = LocalPublicationStore::new(dir.path().join("head"));
        let seal = async || store.seal().await.unwrap();
        let case = Case::new(route, &store, &content, &heads, &seal).await;
        store.test_fail_next_seal();
        let result = case.run(&store, &content, &heads).await;
        case.assert_refused(result, &heads, "unsealed remote objects");
        if route != Route::Restore {
            // A restore seals for itself, so it has met the failure already.
            assert!(store.seal().await.is_err());
            let result = case.run(&store, &content, &heads).await;
            case.assert_refused(result, &heads, "remote objects whose seal failed");
        }
        store.seal().await.unwrap();
        if route == Route::Clone {
            // As over a buffer: the empty sets its check stores need a seal too.
            let result = case.run(&store, &content, &heads).await;
            case.assert_refused(result, &heads, "empty sets not sealed");
            store.seal().await.unwrap();
        }
        let result = case.run(&store, &content, &heads).await;
        case.assert_published(result, &store, &content, &heads, "sealed remote objects")
            .await;
    }
}
