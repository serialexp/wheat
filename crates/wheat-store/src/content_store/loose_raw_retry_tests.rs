use std::os::unix::fs::MetadataExt;
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use futures::executor::block_on;
use wheat_core::{CHUNKED_CONTENT_THRESHOLD, MAX_CONTENT_CHUNK_BYTES};

use super::{
    ContentId, ContentItem, ContentStore, ContentStoreError, Durability, VerifiedContent,
    loose_name,
};
use crate::publication_fault::capture;
use crate::{
    LooseObjectStore, PendingPublications, PublicationBarrier, RecordReferences, RepositoryStage,
    RepositoryStore, SeparateRepositoryStore, StreamExpectation, codec,
};

const CHILD_TRACE: &str = "WHEAT_LOOSE_RAW_RETRY_TEST_CHILD_TRACE";
const NAMESPACE_SYNC: &str = if cfg!(target_os = "macos") {
    "durability.fsync"
} else {
    "durability.directory-sync"
};

#[test]
fn single_retry_with_a_different_delta_hint_settles_the_incumbent_base() {
    retry_with_a_different_hint(
        "single_retry_with_a_different_delta_hint_settles_the_incumbent_base",
        false,
        |store, _, content, hint| ContentStore::put_with_base(store, content, hint).unwrap(),
    );
}

#[test]
fn batch_retry_with_a_different_delta_hint_settles_the_incumbent_base() {
    retry_with_a_different_hint(
        "batch_retry_with_a_different_delta_hint_settles_the_incumbent_base",
        false,
        |store, _, content, hint| put_batch_with_base(store, content, hint).unwrap(),
    );
}

#[test]
fn single_retry_with_whole_fallback_settles_the_incumbent_base() {
    retry_with_a_different_hint(
        "single_retry_with_whole_fallback_settles_the_incumbent_base",
        true,
        |store, _, content, hint| ContentStore::put_with_base(store, content, hint).unwrap(),
    );
}

#[test]
fn batch_retry_with_whole_fallback_settles_the_incumbent_base() {
    retry_with_a_different_hint(
        "batch_retry_with_whole_fallback_settles_the_incumbent_base",
        true,
        |store, _, content, hint| put_batch_with_base(store, content, hint).unwrap(),
    );
}

#[derive(Clone, Copy)]
enum Overlay {
    Stage,
    Pending,
}

impl Overlay {
    fn with_content(self, store: &ContentStore, work: impl FnOnce(&ContentStore)) {
        let repository = separate_store(store);
        let stage = RepositoryStage::new(repository, 16, 1 << 20);
        match self {
            Self::Stage => work(stage.content()),
            Self::Pending => {
                // Keep a real provisional publication in the view, unrelated to
                // the retry. Neither the target nor its base is staged here.
                let pending = VerifiedContent::new(b"unrelated pending blob".to_vec());
                let taken = RepositoryStage::new(separate_store(store), 16, 1 << 20);
                let mut publications = PendingPublications::default();
                block_on(async {
                    taken.put_content([(pending.clone(), None)]).await.unwrap();
                    publications.push(taken.take().await.unwrap());
                });
                let view = publications.over(&stage);
                assert_eq!(view.content().get(pending.id()).unwrap(), pending.bytes());
                work(view.content());
            }
        }
    }
}

fn separate_store(store: &ContentStore) -> SeparateRepositoryStore<LooseObjectStore> {
    SeparateRepositoryStore::new(
        LooseObjectStore::new(store.root.with_file_name("objects")),
        store.clone(),
    )
}

macro_rules! overlay_delta_retry {
    ($name:ident, $overlay:ident, $whole_fallback:expr, $write:path) => {
        #[test]
        fn $name() {
            retry_with_a_different_hint(
                stringify!($name),
                $whole_fallback,
                |store, trace, content, hint| {
                    let start = trace_position(trace);
                    Overlay::$overlay.with_content(store, |view| {
                        assert_eq!(view.get(content.id()).unwrap(), content.bytes());
                        assert_eq!(
                            trace_position(trace),
                            start,
                            "overlay reads must not settle content"
                        );
                        $write(view, content, hint).unwrap();
                    });
                },
            );
        }
    };
}

overlay_delta_retry!(
    v8_stage_single_delta_hint,
    Stage,
    false,
    ContentStore::put_with_base
);
overlay_delta_retry!(v8_stage_batch_delta_hint, Stage, false, put_batch_with_base);
overlay_delta_retry!(
    v8_stage_single_whole_fallback,
    Stage,
    true,
    ContentStore::put_with_base
);
overlay_delta_retry!(
    v8_stage_batch_whole_fallback,
    Stage,
    true,
    put_batch_with_base
);
overlay_delta_retry!(
    v8_pending_single_delta_hint,
    Pending,
    false,
    ContentStore::put_with_base
);
overlay_delta_retry!(
    v8_pending_batch_delta_hint,
    Pending,
    false,
    put_batch_with_base
);
overlay_delta_retry!(
    v8_pending_single_whole_fallback,
    Pending,
    true,
    ContentStore::put_with_base
);
overlay_delta_retry!(
    v8_pending_batch_whole_fallback,
    Pending,
    true,
    put_batch_with_base
);

#[test]
fn v8_separate_repository_publication_retry() {
    retry_with_a_different_hint(
        "v8_separate_repository_publication_retry",
        false,
        |store, _, content, hint| {
            let repository = separate_store(store);
            let written =
                block_on(repository.put_publication(&[], &[ContentItem::new(content, Some(hint))]))
                    .unwrap();
            assert!(written.content.is_empty(), "the target already existed");
        },
    );
}

#[derive(Clone, Copy)]
enum ChunkWrite {
    InMemory,
    Stream,
}

impl ChunkWrite {
    fn put(self, store: &ContentStore, content: VerifiedContent<&[u8]>) {
        match self {
            Self::InMemory => store.put_verified(content).unwrap(),
            Self::Stream => assert_eq!(
                store
                    .put_reader(
                        content.bytes(),
                        StreamExpectation {
                            length: Some(content.len() as u64),
                            sha256: None,
                        },
                    )
                    .unwrap(),
                content.id(),
            ),
        }
    }
}

#[test]
fn v8_stage_chunked_retry() {
    chunked_retry(
        "v8_stage_chunked_retry",
        Overlay::Stage,
        ChunkWrite::InMemory,
    );
}

#[test]
fn v8_stage_stream_retry() {
    chunked_retry("v8_stage_stream_retry", Overlay::Stage, ChunkWrite::Stream);
}

#[test]
fn v8_pending_chunked_retry() {
    chunked_retry(
        "v8_pending_chunked_retry",
        Overlay::Pending,
        ChunkWrite::InMemory,
    );
}

#[test]
fn v8_pending_stream_retry() {
    chunked_retry(
        "v8_pending_stream_retry",
        Overlay::Pending,
        ChunkWrite::Stream,
    );
}

#[test]
fn single_raw_retry_rejects_a_corrupt_incumbent() {
    raw_retry_rejects_a_corrupt_incumbent(ContentStore::put_raw_envelope);
}

#[test]
fn batch_raw_retry_rejects_a_corrupt_incumbent() {
    raw_retry_rejects_a_corrupt_incumbent(|store, id, envelope| {
        store.put_raw_envelopes(&[(id, envelope)], 1)
    });
}

fn put_batch_with_base(
    store: &ContentStore,
    content: VerifiedContent<&[u8]>,
    hint: ContentId,
) -> Result<(), ContentStoreError> {
    store.put_many_with_bases(&[ContentItem::new(content, Some(hint))], 1)
}

fn retry_with_a_different_hint(
    test_name: &str,
    whole_fallback: bool,
    write: impl Fn(&ContentStore, &Path, VerifiedContent<&[u8]>, ContentId),
) {
    let Some(trace) = child_trace(test_name) else {
        return;
    };

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("content");
    let interrupted = ContentStore::new(&root);
    let base_bytes = b"the incumbent names this base, not the caller's hint\n".repeat(128);
    let base = VerifiedContent::new(base_bytes.as_slice());
    let base_path = interrupted.path(base.id());
    let base_shard = base_path.parent().unwrap();
    let target = in_unused_shard(&interrupted, &base_bytes, &[base_shard]);
    let target = VerifiedContent::new(target.as_slice());
    let target_path = interrupted.path(target.id());
    // Neither publishing the hint nor settling the target can incidentally sync
    // the actual base entry: all three names are in distinct shard directories.
    let hint_prefix = if whole_fallback {
        b"\0".as_slice()
    } else {
        base_bytes.as_slice()
    };
    let hint = in_unused_shard(
        &interrupted,
        hint_prefix,
        &[base_shard, target_path.parent().unwrap()],
    );
    let hint = VerifiedContent::new(hint.as_slice());

    interrupted.put_whole(hint).unwrap();
    let incumbent = delta_envelope(base, target.bytes());
    install_legacy_envelope(&interrupted, target.id(), &incumbent);
    interrupt_base_install(&interrupted, temp.path(), base);
    assert_shard_not_synced(&trace, base_shard);

    let store = ContentStore::new(root);
    let start = trace_position(&trace);
    assert_eq!(store.get(target.id()).unwrap(), target.bytes());
    assert_eq!(
        store.record_references(&[target.id()]).unwrap(),
        [RecordReferences::Delta { base: base.id() }]
    );
    assert_eq!(
        trace_position(&trace),
        start,
        "diagnostic reads must not settle content"
    );
    assert_eq!(
        crate::delta::compute_delta(hint.bytes(), target.bytes()).is_none(),
        whole_fallback,
        "the retry must exercise the intended representation"
    );

    write(&store, &trace, target, hint.id());
    assert_eq!(store.get(target.id()).unwrap(), target.bytes());
    match store.record_references(&[target.id()]).unwrap().as_slice() {
        [RecordReferences::None] => (), // A whole replacement has no dependency.
        [RecordReferences::Delta { base: actual }] if !whole_fallback && *actual == hint.id() => (),
        [RecordReferences::Delta { base: actual }] if *actual == base.id() => {
            let audit = fs::read_to_string(&trace).unwrap();
            assert_shard_settled_before_ack(&audit[start..], base_shard, &target_path);
        }
        other => panic!("unexpected retry representation: {other:?}"),
    }
    write(&store, &trace, target, hint.id());
    assert_eq!(store.get(target.id()).unwrap(), target.bytes());
}

fn chunked_retry(test_name: &str, overlay: Overlay, write: ChunkWrite) {
    let Some(trace) = child_trace(test_name) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("content");
    let interrupted = ContentStore::new(&root);
    // The zeros cut into repeated maximum-size chunks, and the short tail
    // is below the minimum cut size. Only the tail needs a legacy delta.
    let tail_len = 8193;
    let mut bytes = Vec::with_capacity(CHUNKED_CONTENT_THRESHOLD as usize + tail_len);
    bytes.resize(CHUNKED_CONTENT_THRESHOLD as usize, 0);
    bytes.extend((0..tail_len).map(|i| (i % 251) as u8));
    let target = VerifiedContent::new(bytes.as_slice());
    let target_path = interrupted.path(target.id());
    let mut chunks = crate::chunker::chunks_of(&bytes);
    let full = VerifiedContent::new(chunks.next().unwrap());
    assert_eq!(full.len(), MAX_CONTENT_CHUNK_BYTES as usize);
    let tail = VerifiedContent::new(chunks.last().unwrap());
    assert_eq!(tail.len(), tail_len);
    let full_path = interrupted.path(full.id());
    let tail_path = interrupted.path(tail.id());
    let base_bytes = in_unused_shard(
        &interrupted,
        &tail.bytes()[..tail_len - 1],
        &[
            full_path.parent().unwrap(),
            tail_path.parent().unwrap(),
            target_path.parent().unwrap(),
        ],
    );
    let base = VerifiedContent::new(base_bytes.as_slice());
    let base_path = interrupted.path(base.id());
    let base_shard = base_path.parent().unwrap();

    interrupted.put_whole(full).unwrap();
    install_legacy_envelope(&interrupted, tail.id(), &delta_envelope(base, tail.bytes()));
    let manifest = crate::content_stream::chunked_envelope(
        target,
        |chunk| {
            assert!(chunk.id() == full.id() || chunk.id() == tail.id());
            Ok(())
        },
        |_| panic!("the fixture must use an inline manifest"),
    )
    .unwrap();
    install_legacy_envelope(&interrupted, target.id(), &manifest);
    interrupt_base_install(&interrupted, temp.path(), base);
    assert_shard_not_synced(&trace, base_shard);

    let store = ContentStore::new(root);
    let assert_tail_delta = || {
        assert_eq!(
            store.record_references(&[tail.id()]).unwrap(),
            [RecordReferences::Delta { base: base.id() }]
        );
    };
    let start = trace_position(&trace);
    overlay.with_content(&store, |view| {
        view.verify(target.id()).unwrap();
        assert_tail_delta();
        assert_eq!(
            trace_position(&trace),
            start,
            "diagnostic reads must not settle content"
        );
        write.put(view, target);
        assert_tail_delta();
        let audit = fs::read_to_string(&trace).unwrap();
        assert_shard_settled_before_ack(&audit[start..], base_shard, &target_path);

        write.put(view, target);
        view.verify(target.id()).unwrap();
    });
}

fn child_trace(test_name: &str) -> Option<PathBuf> {
    // Batch writes can run on a worker thread. Record held directory/witness
    // identities rather than counting thread-local fault sites on that path.
    let Some(trace_dir) = std::env::var_os(CHILD_TRACE) else {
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
        return None;
    };
    Some(Path::new(&trace_dir).join(format!("{}.barriers.tsv", std::process::id())))
}

fn trace_position(trace: &Path) -> usize {
    fs::metadata(trace).unwrap().len() as usize
}

fn interrupt_base_install(store: &ContentStore, temp: &Path, base: VerifiedContent<&[u8]>) {
    let control = ContentStore::new(temp.join("control"));
    control.open_write_root().unwrap();
    let (result, sites) = capture(None, || control.put_whole(base));
    result.unwrap();
    let cut = sites
        .iter()
        .rposition(|&site| site == "directory.rename-install")
        .unwrap()
        + 1;
    assert_eq!(sites.get(cut).copied(), Some(NAMESPACE_SYNC), "{sites:?}");
    let (result, reached) = capture(Some(cut), || store.put_whole(base));
    let Err(ContentStoreError::Io(error)) = result else {
        panic!("expected the base's post-install sync to fail, got {result:?}");
    };
    assert_eq!(
        error.to_string(),
        format!("injected publication error: {NAMESPACE_SYNC}")
    );
    assert_eq!(reached.as_slice(), &sites[..=cut]);
    assert_eq!(store.get(base.id()).unwrap(), base.bytes());
}

fn install_legacy_envelope(store: &ContentStore, id: ContentId, envelope: &[u8]) {
    // Model records from before checked dependency publication. Settle the
    // record's own name before interrupting the base, without calling a writer
    // whose contract now includes checking the dependencies.
    let mut scratch = [0; 64];
    let (prefix, leaf) = loose_name(id, &mut scratch);
    let root = store.open_write_root().unwrap();
    let shard = root.provision_child(prefix, true).unwrap();
    let temporary = OsStr::new(".legacy-retry-fixture");
    let mut file = shard.create_file(temporary).unwrap();
    file.write_all(envelope).unwrap();
    Durability::Durable.sync_file(&file).unwrap();
    let barrier = PublicationBarrier::new("test.legacy-loose-retry", &file).unwrap();
    shard.install(temporary, leaf).unwrap();
    barrier.mutated();
    barrier.sync_private_directory(&shard).unwrap();
    barrier.finish().unwrap().acknowledge();
}

fn in_unused_shard(store: &ContentStore, prefix: &[u8], used_shards: &[&Path]) -> Vec<u8> {
    let mut bytes = prefix.to_vec();
    bytes.push(0);
    for suffix in 0..=u8::MAX {
        *bytes.last_mut().unwrap() = suffix;
        let id = ContentId::of(&bytes);
        if !used_shards.contains(&store.path(id).parent().unwrap()) {
            return bytes;
        }
    }
    panic!("no fixture key in a distinct shard");
}

fn delta_envelope(base: VerifiedContent<&[u8]>, target: &[u8]) -> Vec<u8> {
    let patch =
        crate::delta::compute_delta(base.bytes(), target).expect("fixture must use a delta");
    codec::encode_delta_envelope(target.len(), base.id(), &patch).unwrap()
}

fn assert_shard_not_synced(trace: &Path, shard: &Path) {
    let shard = fs::metadata(shard).unwrap();
    let audit = fs::read_to_string(trace).unwrap();
    assert!(
        !audit.lines().any(|line| {
            let [_, _, phase, _, _, dev, ino] =
                line.split('\t').collect::<Vec<_>>().try_into().unwrap();
            phase == "directory-synced"
                && dev.parse::<u64>() == Ok(shard.dev())
                && ino.parse::<u64>() == Ok(shard.ino())
        }),
        "fixture settled the legacy base before the retry:\n{audit}"
    );
}

fn assert_shard_settled_before_ack(audit: &str, shard: &Path, target: &Path) {
    let shard = fs::metadata(shard).unwrap();
    let target = fs::metadata(target).unwrap();
    let mut synced_shard = HashSet::new();
    let mut settled_shard = false;
    for line in audit.lines() {
        let [
            seq,
            _,
            phase,
            witness_dev,
            witness_ino,
            directory_dev,
            directory_ino,
        ] = line.split('\t').collect::<Vec<_>>().try_into().unwrap();
        if phase == "directory-synced"
            && directory_dev.parse::<u64>() == Ok(shard.dev())
            && directory_ino.parse::<u64>() == Ok(shard.ino())
        {
            synced_shard.insert(seq);
        } else if phase == "finished" && synced_shard.contains(seq) {
            settled_shard = true;
        } else if phase == "acknowledgement"
            && witness_dev.parse::<u64>() == Ok(target.dev())
            && witness_ino.parse::<u64>() == Ok(target.ino())
        {
            assert!(
                settled_shard,
                "target acknowledged before the incumbent base shard settled:\n{audit}"
            );
            return;
        }
    }
    panic!("retry succeeded without a traced target acknowledgement:\n{audit}");
}

fn raw_retry_rejects_a_corrupt_incumbent(
    write: impl Fn(&ContentStore, ContentId, Vec<u8>) -> Result<(), ContentStoreError>,
) {
    let temp = tempfile::tempdir().unwrap();
    let store = ContentStore::new(temp.path().join("content"));
    let base_bytes = b"well-formed delta, but with the wrong reconstructed identity\n".repeat(128);
    let base = VerifiedContent::new(base_bytes.as_slice());
    store.put_whole(base).unwrap();
    let mut expected = base_bytes.clone();
    expected.push(b'a');
    let id = ContentId::of(&expected);
    let candidate = delta_envelope(base, &expected);
    write(&store, id, candidate.clone()).unwrap();
    assert_eq!(store.get(id).unwrap(), expected);

    let mut wrong = expected;
    *wrong.last_mut().unwrap() = b'b';
    let actual = ContentId::of(&wrong);
    let incumbent = delta_envelope(base, &wrong);
    // Deliberately bypass the writer being tested to seed a shape-correct delta
    // whose patch applies to a confirmed base but reconstructs the wrong bytes.
    let path = store.path(id);
    fs::write(&path, &incumbent).unwrap();
    assert!(matches!(
        store.get(id),
        Err(ContentStoreError::Corrupt { expected, actual: found }) if expected == id && found == actual
    ));
    let result = write(&store, id, candidate);
    assert!(
        result.is_err(),
        "raw retry acknowledged a corrupt incumbent"
    );
    assert_eq!(fs::read(path).unwrap(), incumbent);
}
