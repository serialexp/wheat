use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::process::Command;

use futures::executor::block_on;
use wheat_core::{
    ApplicationContext, ContentChunkManifestRecord, ContentChunkRecord, ContentManifestEntries,
    EditOperation, EditRecord, EditTransition, FileKind, FileValue, MAX_CONTENT_CHUNK_BYTES,
    Repository, RepositoryEnvelopeId, RepositoryStateId, RevisionEdits, Tree,
    ViewLabelManifestRecord,
};

use super::*;
use crate::publication_fault::capture;
use crate::{
    Arrival, ImmutableObjectStore, LocalPublicationStore, LooseObjectStore, PublicationError,
    PublicationStore, RecordReferences, RepositoryHead, RepositoryPublicationError,
    RepositoryPublisher, RepositoryReader,
};

const TERMINAL_FLUSH: &str = "durability.device-flush";
#[cfg(target_os = "linux")]
const NAMESPACE_SYNC: &str = "durability.directory-sync";
#[cfg(target_os = "macos")]
const NAMESPACE_SYNC: &str = "durability.fsync";
const CHILD_TRACE: &str = "WHEAT_LOOSE_DEPENDENCY_TEST_CHILD_TRACE";

fn manifest_fixture(store: &ContentStore) -> (ContentId, ContentChunkManifestRecord) {
    let bytes = vec![0x81; MAX_CONTENT_CHUNK_BYTES as usize];
    let chunk = store.put(&bytes).unwrap();
    let mut hasher = ContentId::hasher();
    for _ in 0..5 {
        hasher.update(&bytes);
    }
    let manifest = ContentChunkManifestRecord {
        logical_length: 5 * u64::from(MAX_CONTENT_CHUNK_BYTES),
        entries: ContentManifestEntries::Chunks(vec![
            ContentChunkRecord {
                id: chunk,
                length: MAX_CONTENT_CHUNK_BYTES,
            };
            5
        ]),
    };
    manifest.validate().unwrap();
    (
        ContentId::from_digest(*hasher.finalize().as_bytes()),
        manifest,
    )
}

fn assert_injected(result: Result<(), ContentStoreError>, site: &str) {
    let Err(ContentStoreError::Io(error)) = result else {
        panic!("expected the injected {site} I/O error, got {result:?}");
    };
    assert_eq!(
        error.to_string(),
        format!("injected publication error: {site}")
    );
}

#[test]
fn loose_checked_manifest_retry_must_cross_terminal_barrier() {
    let Some(trace) = child_trace("loose_checked_manifest_retry_must_cross_terminal_barrier")
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let control = ContentStore::new(temp.path().join("control"));
    let (id, manifest) = manifest_fixture(&control);
    let (installed, install_sites) = capture(None, || control.put_checked_manifest(id, &manifest));
    installed.unwrap();
    // Earlier dependency barriers, if any, must pass. Cut the manifest's own
    // final full sync, which happens after its name becomes visible.
    assert_eq!(install_sites.last().copied(), Some(TERMINAL_FLUSH));
    let interrupted = |name| {
        let root = temp.path().join(name);
        let store = ContentStore::new(&root);
        assert_eq!(manifest_fixture(&store), (id, manifest.clone()));
        let (installed, sites) = capture(Some(install_sites.len() - 1), || {
            store.put_checked_manifest(id, &manifest)
        });
        assert_injected(installed, TERMINAL_FLUSH);
        assert_eq!(sites, install_sites);
        assert_eq!(store.chunk_manifest(id).unwrap(), Some(manifest.clone()));
        store.verify(id).unwrap();
        // Use a new handle that sees the name but did not attempt publication.
        ContentStore::new(root)
    };

    let store = interrupted("retry");
    let trace_start = trace_position(&trace);
    let (retried, retry_sites) = capture(None, || store.put_checked_manifest(id, &manifest));
    retried.unwrap();
    assert_eq!(
        retry_sites.last().copied(),
        Some(TERMINAL_FLUSH),
        "a retry acknowledged a visible manifest without settling it: {retry_sites:?}"
    );
    let path = store.path(id);
    assert_namespace_synced_before_ack(&trace, trace_start, path.parent().unwrap(), &path);
    store.verify(id).unwrap();

    let store = interrupted("retry-with-fault");
    let (retried, sites) = capture(Some(retry_sites.len() - 1), || {
        store.put_checked_manifest(id, &manifest)
    });
    assert_injected(retried, TERMINAL_FLUSH);
    assert_eq!(sites, retry_sites);
    store.put_checked_manifest(id, &manifest).unwrap();
    store.verify(id).unwrap();
}

#[test]
fn loose_checked_manifest_must_not_adopt_unverified_incumbent() {
    let temp = tempfile::tempdir().unwrap();
    let store = ContentStore::new(temp.path().join("content"));
    let (id, manifest) = manifest_fixture(&store);
    store.check_manifest(id, &manifest).unwrap();

    // Shape-correct and all chunks exist, but the competing on-disk envelope
    // doesn't describe this id. Seed it independently of any checked API.
    let wrong = store
        .put(&vec![0x19; MAX_CONTENT_CHUNK_BYTES as usize])
        .unwrap();
    let mut incumbent = manifest.clone();
    let ContentManifestEntries::Chunks(chunks) = &mut incumbent.entries else {
        unreachable!("fixture uses direct chunks");
    };
    chunks[0].id = wrong;
    let path = store.path(id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, codec::encode_chunked_envelope(&incumbent).unwrap()).unwrap();
    assert_eq!(store.chunk_manifest(id).unwrap(), Some(incumbent));
    assert!(matches!(
        store.verify(id),
        Err(ContentStoreError::Corrupt { expected, .. }) if expected == id
    ));

    if store.put_checked_manifest(id, &manifest).is_ok() {
        store
            .verify(id)
            .expect("checked write acknowledged an unchecked incumbent");
    }
}

#[test]
fn loose_single_delta_requires_base_namespace_sync() {
    delta_requires_base_namespace_sync(
        "loose_single_delta_requires_base_namespace_sync",
        |store, target, base| store.put_with_base(target, base),
    );
}

#[test]
fn loose_batch_delta_requires_base_namespace_sync() {
    delta_requires_base_namespace_sync(
        "loose_batch_delta_requires_base_namespace_sync",
        |store, target, base| store.put_many_with_bases(&[ContentItem::new(target, Some(base))], 1),
    );
}

fn delta_requires_base_namespace_sync(
    test_name: &str,
    write: impl FnOnce(
        &ContentStore,
        VerifiedContent<&[u8]>,
        ContentId,
    ) -> Result<(), ContentStoreError>,
) {
    let Some(trace) = child_trace(test_name) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let control = ContentStore::new(temp.path().join("control"));
    let root = temp.path().join("content");
    let pending = ContentStore::new(&root);
    let base_bytes =
        b"namespace settlement precedes durable dependency acknowledgement\n".repeat(128);
    let base = VerifiedContent::new(base_bytes.as_slice());
    let base_path = pending.path(base.id());
    let base_shard = base_path.parent().unwrap();
    let mut target_bytes = base_bytes.clone();
    target_bytes.push(0);
    // If the keys share a shard, syncing the target's own directory can also
    // sync the base entry, hiding the bug this fixture is meant to expose.
    let target_id = (0..=u8::MAX)
        .find_map(|suffix| {
            *target_bytes.last_mut().unwrap() = suffix;
            let id = ContentId::of(&target_bytes);
            (pending.path(id).parent().unwrap() != base_shard).then_some(id)
        })
        .expect("a target in a different shard");
    assert!(crate::delta::compute_delta(&base_bytes, &target_bytes).is_some());

    let (result, sites) = capture(None, || control.put_whole(base));
    result.unwrap();
    let rename = sites
        .iter()
        .rposition(|&site| site == "directory.rename-install")
        .unwrap();
    let cut = rename + 1;
    assert_eq!(sites.get(cut).copied(), Some(NAMESPACE_SYNC), "{sites:?}");
    let (result, reached) = capture(Some(cut), || pending.put_whole(base));
    assert_injected(result, NAMESPACE_SYNC);
    assert_eq!(reached.as_slice(), &sites[..=cut]);
    assert_eq!(pending.get(base.id()).unwrap(), base_bytes);

    let trace_start = trace_position(&trace);
    let store = ContentStore::new(root);
    assert!(!store.observed_contains(target_id));
    write(
        &store,
        VerifiedContent::new(target_bytes.as_slice()),
        base.id(),
    )
    .unwrap();
    assert_eq!(store.get(target_id).unwrap(), target_bytes);
    match store.record_references(&[target_id]).unwrap().as_slice() {
        [RecordReferences::None] => (), // Whole fallback needs no base evidence.
        [RecordReferences::Delta { base: actual }] if *actual == base.id() => {
            assert_namespace_synced_before_ack(
                &trace,
                trace_start,
                base_shard,
                &store.path(target_id),
            );
        }
        other => panic!("unexpected target references: {other:?}"),
    }
}

fn child_trace(test_name: &str) -> Option<PathBuf> {
    // The recorder caches its configuration per process; don't mutate its
    // environment inside a test process that may have already used a barrier.
    if let Some(trace_dir) = std::env::var_os(CHILD_TRACE) {
        return Some(PathBuf::from(trace_dir).join(format!("{}.barriers.tsv", std::process::id())));
    }
    let trace = tempfile::tempdir().unwrap();
    let trace_dir = trace.path().canonicalize().unwrap();
    let (_, module) = module_path!().split_once("::").unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test_name}"), "--nocapture"])
        .env(CHILD_TRACE, &trace_dir)
        .env("WHEAT_PUBLICATION_TEST_TRACE_DIR", &trace_dir)
        .output()
        .unwrap();
    assert!(
        output.status.success() && fs::read_dir(trace_dir).unwrap().count() == 1,
        "publication trace child did not pass: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    None
}

fn trace_position(trace: &Path) -> usize {
    fs::metadata(trace).unwrap().len() as usize
}

fn assert_namespace_synced_before_ack(
    trace: &Path,
    trace_start: usize,
    required_shard: &Path,
    target: &Path,
) {
    let required = fs::metadata(required_shard).unwrap();
    let target = fs::metadata(target).unwrap();
    let audit = fs::read_to_string(trace).unwrap();
    let audit = &audit[trace_start..];
    let mut synced_shard = HashSet::new();
    let mut settled_shard = false;
    for line in audit.lines() {
        let [
            sequence,
            _site,
            phase,
            witness_device,
            witness_inode,
            directory_device,
            directory_inode,
        ] = line.split('\t').collect::<Vec<_>>().try_into().unwrap();
        match phase {
            "directory-synced"
                if directory_device.parse::<u64>() == Ok(required.dev())
                    && directory_inode.parse::<u64>() == Ok(required.ino()) =>
            {
                synced_shard.insert(sequence);
            }
            "finished" if synced_shard.contains(sequence) => settled_shard = true,
            "acknowledgement"
                if witness_device.parse::<u64>() == Ok(target.dev())
                    && witness_inode.parse::<u64>() == Ok(target.ino()) =>
            {
                assert!(
                    settled_shard,
                    "target acknowledged before the required shard settled:\n{audit}"
                );
                return;
            }
            _ => (),
        }
    }
    panic!("write returned success without a traced target acknowledgement:\n{audit}");
}

#[test]
fn loose_full_publication_forced_checks_delta_closure() {
    let Some(trace) = child_trace("loose_full_publication_forced_checks_delta_closure") else {
        return;
    };
    let fixture = InterruptedDeltaPublication::new(&trace);
    let start = trace_position(&trace);
    block_on(
        fixture
            .reader()
            .validate_arrival(fixture.envelope, Arrival::Forced),
    )
    .unwrap();
    fixture.assert_base_settled(&trace, start);
}

#[test]
fn loose_full_publication_prepare_checks_delta_closure() {
    let Some(trace) = child_trace("loose_full_publication_prepare_checks_delta_closure") else {
        return;
    };
    let fixture = InterruptedDeltaPublication::new(&trace);
    let start = trace_position(&trace);
    let envelope = block_on(
        fixture
            .publisher()
            .prepare_envelope(fixture.state, &fixture.labels),
    )
    .unwrap();
    assert_eq!(envelope, fixture.envelope);
    fixture.assert_base_settled(&trace, start);
}

#[test]
fn loose_full_publication_initialize_checks_delta_closure() {
    let Some(trace) = child_trace("loose_full_publication_initialize_checks_delta_closure") else {
        return;
    };
    let fixture = InterruptedDeltaPublication::new(&trace);
    let start = trace_position(&trace);
    let (result, sites) = capture(None, || {
        block_on(fixture.publisher().initialize_envelope(fixture.envelope))
    });
    let head = RepositoryHead::initial(fixture.envelope);
    assert_eq!(result.unwrap(), head);
    assert_eq!(fixture.heads.read().unwrap(), head);
    let base_flush = fixture.assert_base_settled(&trace, start);
    assert_namespace_synced_before_ack(&trace, start, &fixture.base_shard, &fixture.head_path);

    // Initialization has no metadata writes before validation. Its terminal
    // checkpoints correspond, in order, to the device barriers in the trace.
    // Recreate the interrupted closure (not a retry over the settled fixture).
    let cut = terminal_flush_cut(&sites, base_flush);
    let interrupted = InterruptedDeltaPublication::new(&trace);
    let (result, reached) = capture(Some(cut), || {
        block_on(
            interrupted
                .publisher()
                .initialize_envelope(interrupted.envelope),
        )
    });
    let Err(RepositoryPublicationError::Content(error)) = result else {
        panic!("base barrier failure did not reject initialization: {result:?}");
    };
    assert_injected(Err(error), TERMINAL_FLUSH);
    assert_eq!(reached.as_slice(), &sites[..=cut]);
    assert!(matches!(
        interrupted.heads.read(),
        Err(PublicationError::Missing)
    ));
}

#[test]
fn loose_incremental_publication_checks_delta_closure() {
    let Some(trace) = child_trace("loose_incremental_publication_checks_delta_closure") else {
        return;
    };
    let (fixture, predecessor) = InterruptedDeltaPublication::for_advance(&trace);
    let start = trace_position(&trace);
    let (result, sites) = capture(None, || {
        block_on(
            fixture
                .publisher()
                .publish_envelope(predecessor, fixture.envelope),
        )
    });
    let head = predecessor.next(fixture.envelope).unwrap();
    assert_eq!(result.unwrap(), head);
    assert_eq!(fixture.heads.read().unwrap(), head);
    let base_flush = fixture.assert_base_settled(&trace, start);
    assert_namespace_synced_before_ack(&trace, start, &fixture.base_shard, &fixture.head_path);

    // With the predecessor initialized, the advance has no standalone metadata
    // flushes before validating content. Fail the traced base barrier, not the
    // head's own terminal flush (which is after the replace).
    let cut = terminal_flush_cut(&sites, base_flush);
    let (interrupted, predecessor) = InterruptedDeltaPublication::for_advance(&trace);
    let (result, reached) = capture(Some(cut), || {
        block_on(
            interrupted
                .publisher()
                .publish_envelope(predecessor, interrupted.envelope),
        )
    });
    let Err(RepositoryPublicationError::Content(error)) = result else {
        panic!("base barrier failure did not reject the head advance: {result:?}");
    };
    assert_injected(Err(error), TERMINAL_FLUSH);
    assert_eq!(reached.as_slice(), &sites[..=cut]);
    assert_eq!(interrupted.heads.read().unwrap(), predecessor);
}

#[test]
fn loose_bootstrap_validation_checks_delta_closure() {
    let Some(trace) = child_trace("loose_bootstrap_validation_checks_delta_closure") else {
        return;
    };
    let fixture = InterruptedDeltaPublication::new(&trace);
    let start = trace_position(&trace);
    let report = block_on(fixture.reader().validate_bootstrap(fixture.envelope)).unwrap();
    assert_eq!(report.content, 1);
    fixture.assert_base_settled(&trace, start);
}

#[test]
fn loose_bootstrap_arrival_checks_delta_closure() {
    let Some(trace) = child_trace("loose_bootstrap_arrival_checks_delta_closure") else {
        return;
    };
    let fixture = InterruptedDeltaPublication::new(&trace);
    let start = trace_position(&trace);
    block_on(
        fixture
            .reader()
            .validate_arrival(fixture.envelope, Arrival::Bootstrap),
    )
    .unwrap();
    fixture.assert_base_settled(&trace, start);
}

fn terminal_flush_cut(sites: &[&str], flush: usize) -> usize {
    sites
        .iter()
        .enumerate()
        .filter(|&(_, &site)| site == TERMINAL_FLUSH)
        .nth(flush)
        .unwrap()
        .0
}

struct InterruptedDeltaPublication {
    _temp: tempfile::TempDir,
    content: ContentStore,
    objects: LooseObjectStore,
    heads: LocalPublicationStore,
    base_shard: PathBuf,
    head_path: PathBuf,
    state: RepositoryStateId,
    labels: ViewLabelManifestRecord,
    envelope: RepositoryEnvelopeId,
}

impl InterruptedDeltaPublication {
    fn new(trace: &Path) -> Self {
        Self::with_repository(trace, |_, target, _| {
            let repository = Repository::new(Tree::from([(
                "file".to_owned(),
                FileValue {
                    content: target,
                    kind: FileKind::Regular,
                },
            )]));
            (repository, ())
        })
        .0
    }

    fn for_advance(trace: &Path) -> (Self, RepositoryHead) {
        // The builder initializes the trusted predecessor before the base write
        // is cut, so no fixture publication follows the interruption.
        Self::with_repository(trace, |publisher, target, target_bytes| {
            let mut repository = Repository::new(Tree::new());
            assert!(repository.canonical_closure().required_content.is_empty());
            let predecessor = block_on(publisher.initialize(&repository)).unwrap();
            // Author against a separate store so building the valid revision
            // doesn't prove the interrupted dependency in the publication store.
            let authoring = tempfile::tempdir().unwrap();
            let content = ContentStore::new(authoring.path().join("content"));
            assert_eq!(content.put(target_bytes).unwrap(), target);
            let edit = EditRecord::new(
                "file",
                EditOperation::ExactFile {
                    expected: None,
                    replacement: Some(FileValue {
                        content: target,
                        kind: FileKind::Regular,
                    }),
                },
            )
            .unwrap();
            let id = edit.id();
            let basis = repository.base_view().id;
            repository
                .create_change_with_id(
                    basis,
                    basis,
                    "01890f2d-3c4b-7a68-9abc-def012345678".parse().unwrap(),
                    [],
                    RevisionEdits {
                        edits: [(id, edit)].into(),
                        transition: EditTransition {
                            added: [id].into(),
                            ..EditTransition::default()
                        },
                    },
                    ApplicationContext::new(&content),
                )
                .unwrap();
            (repository, predecessor)
        })
    }

    fn with_repository<T>(
        trace: &Path,
        build: impl FnOnce(
            &RepositoryPublisher<'_, LooseObjectStore, LocalPublicationStore>,
            ContentId,
            &[u8],
        ) -> (Repository, T),
    ) -> (Self, T) {
        let temp = tempfile::tempdir().unwrap();
        let content_root = temp.path().join("content");
        let content = ContentStore::new(&content_root);
        let objects = LooseObjectStore::new(temp.path().join("objects"));
        let head_path = temp.path().join("repository.head");
        let heads = LocalPublicationStore::new(&head_path);
        let base_bytes = b"only the delta target is in the logical inventory\n".repeat(128);
        let base = VerifiedContent::new(base_bytes.as_slice());
        let base_path = content.path(base.id());
        let base_shard = base_path.parent().unwrap().to_path_buf();
        let mut target_bytes = base_bytes.clone();
        target_bytes.push(0);
        let target = (0..=u8::MAX)
            .find_map(|suffix| {
                *target_bytes.last_mut().unwrap() = suffix;
                let id = ContentId::of(&target_bytes);
                (id.as_bytes()[0] != base.id().as_bytes()[0]).then_some(id)
            })
            .expect("a target in a different shard");
        let target_path = content.path(target);
        let target_shard = target_path.parent().unwrap();
        let patch = crate::delta::compute_delta(&base_bytes, &target_bytes).unwrap();
        let encoded = codec::encode_delta_envelope(target_bytes.len(), base.id(), &patch).unwrap();

        // Seed the legacy delta without a checked writer, which must no longer
        // create it over an unconfirmed base. Complete its own publication
        // before cutting the base write so no later fixture write settles it.
        install_legacy_delta(&content, target, &encoded);

        let publisher = RepositoryPublisher::new(&objects, &content, &heads);
        let (repository, extra) = build(&publisher, target, &target_bytes);
        let closure = repository.canonical_closure();
        assert_eq!(closure.required_content.len(), 1);
        assert!(closure.required_content.contains(&target));
        let state = closure.state.id;
        let labels = ViewLabelManifestRecord {
            labels: Default::default(),
        };
        let envelope = block_on(async {
            for object in closure.objects {
                objects
                    .put_if_absent(object.id, &object.bytes)
                    .await
                    .unwrap();
            }
            publisher.stage_envelope(state, &labels).await.unwrap()
        });
        let control = ContentStore::new(temp.path().join("control"));
        control.open_write_root().unwrap();
        let (result, sites) = capture(None, || control.put_whole(base));
        result.unwrap();
        let cut = sites
            .iter()
            .rposition(|&site| site == "directory.rename-install")
            .unwrap()
            + 1;
        assert_eq!(sites.get(cut).copied(), Some(NAMESPACE_SYNC), "{sites:?}");
        let (result, reached) = capture(Some(cut), || content.put_whole(base));
        assert_injected(result, NAMESPACE_SYNC);
        assert_eq!(reached.as_slice(), &sites[..=cut]);

        let content = ContentStore::new(content_root);
        let audit = fs::read_to_string(trace).unwrap();
        assert!(namespace_flush(&audit, target_shard).is_some());
        assert!(namespace_flush(&audit, &base_shard).is_none());
        // Diagnostic validation must still see the intact record without
        // settling its dependency. Also forbid a whole-content fallback.
        let start = trace_position(trace);
        assert_eq!(content.get(target).unwrap(), target_bytes);
        assert_eq!(
            content.record_references(&[target]).unwrap(),
            [RecordReferences::Delta { base: base.id() }]
        );
        block_on(RepositoryReader::new(&objects, &content).validate_envelope(envelope)).unwrap();
        let audit = fs::read_to_string(trace).unwrap();
        assert!(namespace_flush(&audit[start..], &base_shard).is_none());
        (
            Self {
                _temp: temp,
                content,
                objects,
                heads,
                base_shard,
                head_path,
                state,
                labels,
                envelope,
            },
            extra,
        )
    }

    fn publisher(&self) -> RepositoryPublisher<'_, LooseObjectStore, LocalPublicationStore> {
        RepositoryPublisher::new(&self.objects, &self.content, &self.heads)
    }

    fn reader(&self) -> RepositoryReader<'_, LooseObjectStore> {
        RepositoryReader::new(&self.objects, &self.content)
    }

    fn assert_base_settled(&self, trace: &Path, start: usize) -> usize {
        let audit = fs::read_to_string(trace).unwrap();
        let audit = &audit[start..];
        namespace_flush(audit, &self.base_shard).unwrap_or_else(|| {
            panic!("publication returned without settling the base shard:\n{audit}")
        })
    }
}

fn install_legacy_delta(content: &ContentStore, id: ContentId, encoded: &[u8]) {
    let mut scratch = [0; 64];
    let (prefix, leaf) = loose_name(id, &mut scratch);
    let root = content.open_write_root().unwrap();
    let shard = root.provision_child(prefix, true).unwrap();
    let temporary = OsStr::new(".legacy-delta");
    let mut file = shard.create_file(temporary).unwrap();
    file.write_all(encoded).unwrap();
    Durability::Durable.sync_file(&file).unwrap();
    let barrier = crate::PublicationBarrier::new("test.legacy-loose-delta", &file).unwrap();
    shard.install(temporary, leaf).unwrap();
    barrier.mutated();
    barrier.sync_private_directory(&shard).unwrap();
    barrier.finish().unwrap().acknowledge();
}

// Return the terminal flush ordinal only if the same barrier synced this exact
// directory and finished. A flush witnessing only the delta's own shard does
// not authorize this dependency.
fn namespace_flush(audit: &str, shard: &Path) -> Option<usize> {
    let shard = fs::metadata(shard).unwrap();
    let mut synced = HashSet::new();
    let mut flushes = Vec::new();
    for line in audit.lines() {
        let [sequence, _, phase, _, _, device, inode] =
            line.split('\t').collect::<Vec<_>>().try_into().unwrap();
        match phase {
            "directory-synced"
                if device.parse::<u64>() == Ok(shard.dev())
                    && inode.parse::<u64>() == Ok(shard.ino()) =>
            {
                synced.insert(sequence);
            }
            "device-barrier-start" => flushes.push(sequence),
            "finished" if synced.contains(sequence) => {
                return flushes.iter().position(|&flush| flush == sequence);
            }
            _ => (),
        }
    }
    None
}
