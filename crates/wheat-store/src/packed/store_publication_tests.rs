//! Exercise returned syscall errors, then reopen and retry the same maintenance.

use std::path::Path;

use futures::executor::block_on;
use wheat_core::{DirectoryEntry, DirectoryNode, Repository, RepositoryEnvelopeId, Tree, TreeId};

use super::*;
use crate::{
    CollectableStructure, PinnedObjects, PoolHeads, RepositoryPublisher, SnapshotLimits,
    collect_structure,
    publication_fault::{capture, capture_named},
    validate_heads,
};

const CONTENT: &[u8] = b"sweep must not remove content";

#[cfg(target_os = "macos")]
fn assert_pending_loose_content(store: &PackedObjectStore, key: [u8; 32]) {
    let catalog = store.catalog().unwrap();
    assert_eq!(
        catalog.pending_loose().unwrap(),
        [(LooseKind::Content, key)]
    );
    assert!(catalog.loose_ids(LooseKind::Content).unwrap().is_empty());
    assert_eq!(catalog.loose_bytes().unwrap().content, 0);
}

#[cfg(target_os = "macos")]
fn assert_loose_content_settled(store: &PackedObjectStore, content: VerifiedContent<&[u8]>) {
    let id = content.id();
    let path = store.engine.loose.path(LooseKind::Content, id.as_bytes());
    let physical_len = fs::metadata(path).unwrap().len();
    let catalog = store.catalog().unwrap();
    assert!(catalog.pending_loose().unwrap().is_empty());
    assert_eq!(
        catalog.loose_ids(LooseKind::Content).unwrap(),
        [*id.as_bytes()]
    );
    assert_eq!(catalog.loose_bytes().unwrap().content, physical_len);
    drop(catalog);
    assert_eq!(store.content_store().get(id).unwrap(), content.bytes());
}

#[cfg(target_os = "macos")]
fn assert_loose_retry_refused(store: &PackedObjectStore, content: VerifiedContent<&[u8]>) {
    let key = *content.id().as_bytes();
    assert_pending_loose_content(store, key);
    let retry = block_on(store.put_publication(&[], &[ContentItem::new(content, None)]));
    assert!(
        matches!(
            retry,
            Err(RepositoryStoreError::Objects(ObjectStoreError::Integrity(
                _
            )))
        ),
        "same-handle admission must refuse an orphaned loose intent: {retry:?}"
    );
    assert_pending_loose_content(store, key);
}

#[test]
fn packed_loose_batch_flushes_once_before_settlement_and_reconciles_on_retry() {
    let dir = tempfile::tempdir().unwrap();
    let store =
        PackedObjectStore::create_with_loose_threshold(dir.path().join("store"), 0).unwrap();
    let inputs = [
        b"one loose blob".as_slice(),
        b"another loose blob".as_slice(),
    ];
    let verified = inputs.map(VerifiedContent::new);
    let content = store.content_store();
    let run = || content.put_many(&verified, 1);
    let (result, sites) = capture(None, run);
    result.unwrap();
    assert_eq!(
        sites
            .iter()
            .filter(|site| **site == "durability.device-flush")
            .count(),
        2, // One durable SQL intent, one terminal loose namespace barrier.
        "{sites:?}"
    );
    #[cfg(target_os = "macos")]
    assert_eq!(
        sites
            .iter()
            .filter(|&&site| site == "sqlite.strict.wal.device-sync")
            .count(),
        1,
        "{sites:?}"
    );

    let other = tempfile::tempdir().unwrap();
    let storage = other.path().join("store");
    let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
    let content = store.content_store();
    let terminal = sites
        .iter()
        .rposition(|site| *site == "durability.device-flush")
        .unwrap();
    let (result, observed) = capture(Some(terminal), || content.put_many(&verified, 1));
    assert_reached(&sites, &observed, terminal);
    assert!(matches!(result, Err(ContentStoreError::Io(error))
        if error.to_string().contains("durability.device-flush")));
    assert_eq!(
        store
            .engine
            .catalog
            .exclusive()
            .unwrap()
            .pending_loose()
            .unwrap()
            .len(),
        inputs.len()
    );
    for (record, bytes) in verified.iter().zip(inputs) {
        assert_eq!(content.get(record.id()).unwrap(), bytes);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let (retry, retry_sites) = capture(None, || content.put_many(&verified, 1));
        retry.unwrap();
        assert_eq!(
            retry_sites
                .iter()
                .filter(|site| **site == "durability.device-flush")
                .count(),
            2,
            "{retry_sites:?}"
        );
    }
    #[cfg(target_os = "macos")]
    {
        let retry_items = verified.map(|record| ContentItem::new(record, None));
        assert_eq!(store.stored_bytes().unwrap().loose_content, 0);
        let retry = block_on(store.put_publication(&[], &retry_items));
        assert!(
            matches!(
                retry,
                Err(RepositoryStoreError::Objects(ObjectStoreError::Integrity(
                    _
                )))
            ),
            "same-handle admission must refuse the unsettled loose batch: {retry:?}"
        );
        assert_eq!(
            store.catalog().unwrap().pending_loose().unwrap().len(),
            inputs.len()
        );
        assert_eq!(store.stored_bytes().unwrap().loose_content, 0);
        drop(content);
        assert!(matches!(store.close(), Err(ObjectStoreError::Integrity(_))));
        let reopened = PackedObjectStore::open(&storage).unwrap();
        let physical_bytes: u64 = verified
            .iter()
            .map(|record| {
                let id = record.id();
                let loose = reopened
                    .engine
                    .loose
                    .path(LooseKind::Content, id.as_bytes());
                assert_eq!(reopened.content_store().get(id).unwrap(), record.bytes());
                fs::metadata(loose).unwrap().len()
            })
            .sum();
        assert!(
            reopened
                .catalog()
                .unwrap()
                .pending_loose()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reopened.stored_bytes().unwrap().loose_content,
            physical_bytes
        );
        reopened.close().unwrap();
    }
    #[cfg(not(target_os = "macos"))]
    {
        drop(content);
        store.close().unwrap();
        let reopened = PackedObjectStore::open(&storage).unwrap();
        assert!(
            reopened
                .engine
                .catalog
                .exclusive()
                .unwrap()
                .pending_loose()
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(target_os = "macos")]
fn assert_diagnostic_visibility(store: &PackedObjectStore, value: VerifiedContent<&[u8]>) {
    let content = store.content_store();
    let ((), sites) = capture(None, || {
        assert!(content.observed_contains(value.id()));
        assert_eq!(
            content.logical_length(value.id()).unwrap(),
            value.len() as u64
        );
        assert_eq!(content.get(value.id()).unwrap(), value.bytes());
    });
    assert!(!sites.contains(&"durability.device-flush"), "{sites:?}");
}

#[cfg(target_os = "macos")]
fn assert_only_pending_leaf(store: &PackedObjectStore, key: [u8; 32]) {
    let catalog = store.catalog().unwrap();
    assert_eq!(
        catalog.pending_loose().unwrap(),
        [(LooseKind::Content, key)]
    );
    assert!(
        !catalog
            .loose_ids(LooseKind::Content)
            .unwrap()
            .contains(&key)
    );
}

#[cfg(target_os = "macos")]
type PublicationAttempt = (&'static str, Result<(), RepositoryStoreError>);

#[cfg(target_os = "macos")]
fn with_failed_loose_terminal<const N: usize>(
    value: VerifiedContent<&[u8]>,
    retry: impl Fn(&PackedObjectStore, ContentId) -> [PublicationAttempt; N],
) {
    // Keep the hint's base in a segment so the only pending row after the
    // injected failure belongs to `value` (not its base or any of its chunks).
    let base = b"packed base";
    let setup = |path: &Path| {
        let store = PackedObjectStore::create_with_loose_threshold(path, base.len()).unwrap();
        let base_id = store.content_store().put(base).unwrap();
        (store, base_id)
    };
    let items = [ContentItem::new(value, None)];
    let publish = |store: &PackedObjectStore| block_on(store.put_publication(&[], &items));
    let baseline = tempfile::tempdir().unwrap();
    let (store, _) = setup(&baseline.path().join("store"));
    let (result, sites) = capture(None, || publish(&store));
    result.unwrap();
    let terminal = sites
        .iter()
        .rposition(|site| *site == "durability.device-flush")
        .unwrap();
    store.close().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (store, base_id) = setup(&path);
    let (result, observed) = capture(Some(terminal), || publish(&store));
    assert_reached(&sites, &observed, terminal);
    assert!(
        matches!(result, Err(RepositoryStoreError::Content(ContentStoreError::Io(error)))
        if error.to_string().contains("durability.device-flush"))
    );
    let key = *value.id().as_bytes();
    assert_only_pending_leaf(&store, key);
    assert_diagnostic_visibility(&store, value);
    let pending = retry(&store, base_id);
    assert_only_pending_leaf(&store, key);
    assert_diagnostic_visibility(&store, value);
    assert!(matches!(store.close(), Err(ObjectStoreError::Integrity(_))));

    let reopened = PackedObjectStore::open(&path).unwrap();
    assert!(
        reopened
            .catalog()
            .unwrap()
            .pending_loose()
            .unwrap()
            .is_empty()
    );
    assert_diagnostic_visibility(&reopened, value);
    for (name, result) in retry(&reopened, base_id) {
        assert!(result.is_ok(), "{name} refused a settled retry: {result:?}");
    }
    reopened.close().unwrap();
    assert!(
        pending.iter().all(|(_, result)| result.is_err()),
        "an acknowledgement escaped a failed terminal barrier: {pending:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn packed_pending_content_cannot_initialize_an_envelope() {
    use crate::{LocalPublicationStore, LooseObjectStore, PublicationStore, RepositoryReader};
    use wheat_core::{FileKind, FileValue, ViewLabelManifestRecord};

    let value =
        VerifiedContent::new(b"content already visible before its terminal flush".as_slice());
    with_failed_loose_terminal(value, |store, _| {
        let dir = tempfile::tempdir().unwrap();
        let objects = LooseObjectStore::new(dir.path().join("objects"));
        let content = store.content_store();
        let heads = LocalPublicationStore::new(dir.path().join("head"));
        let repository = Repository::new(Tree::from([(
            "file".to_owned(),
            FileValue {
                content: value.id(),
                kind: FileKind::Regular,
            },
        )]));
        block_on(async {
            let publisher = RepositoryPublisher::new(&objects, &content, &heads);
            let closure = publisher.prepare(&repository).await.unwrap();
            let labels = ViewLabelManifestRecord {
                labels: Default::default(),
            };
            let envelope = publisher
                .stage_envelope(closure.state.id, &labels)
                .await
                .unwrap();
            RepositoryReader::new(&objects, &content)
                .validate_envelope(envelope)
                .await
                .unwrap();
            let prepared = publisher.prepare_envelope(closure.state.id, &labels).await;
            let initialized = publisher.initialize_envelope(envelope).await;
            assert_eq!(heads.read().is_ok(), initialized.is_ok());
            assert_eq!(prepared.is_ok(), initialized.is_ok());
            [(
                "initial publication",
                initialized.map(drop).map_err(|error| match error {
                    crate::RepositoryPublicationError::Content(error) => error.into(),
                    unexpected => panic!("unexpected initial publication error: {unexpected}"),
                }),
            )]
        })
    });
}

#[cfg(target_os = "macos")]
fn retry_hinted(
    store: &PackedObjectStore,
    value: VerifiedContent<&[u8]>,
    base_id: ContentId,
) -> [PublicationAttempt; 3] {
    let content = store.content_store();
    let items = [ContentItem::new(value, Some(base_id))];
    [
        (
            "put_with_base",
            content.put_with_base(value, base_id).map_err(Into::into),
        ),
        (
            "put_many_with_bases",
            content.put_many_with_bases(&items, 1).map_err(Into::into),
        ),
        (
            "put_publication with hint",
            block_on(store.put_publication(&[], &items)).map(drop),
        ),
    ]
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_pending_ack_failed_terminal_hinted() {
    let value = VerifiedContent::new(b"loose value with a base hint".as_slice());
    with_failed_loose_terminal(value, |store, base_id| retry_hinted(store, value, base_id));
}

#[cfg(target_os = "macos")]
fn publish_streamed_chunked(
    store: &PackedObjectStore,
    value: VerifiedContent<&[u8]>,
) -> Result<(), RepositoryStoreError> {
    let mut writer = store.content_store().writer_for_length(value.len() as u64);
    writer
        .write_all(value.bytes())
        .map_err(ContentStoreError::Io)?;
    writer.finish(Some(value.id()))?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_pending_ack_failed_terminal_chunked_manifest() {
    let bytes = vec![0x4b; wheat_core::CHUNKED_CONTENT_THRESHOLD as usize + 1];
    let value = VerifiedContent::new(bytes.as_slice());
    with_failed_loose_terminal(value, |store, _| {
        CHUNKED_ADAPTERS.map(|(name, publish)| (name, publish(store, value)))
    });
}

#[cfg(target_os = "macos")]
type PublishChunked =
    fn(&PackedObjectStore, VerifiedContent<&[u8]>) -> Result<(), RepositoryStoreError>;

#[cfg(target_os = "macos")]
const CHUNKED_ADAPTERS: [(&str, PublishChunked); 3] = [
    ("put_verified chunked", |store, value| {
        store
            .content_store()
            .put_verified(value)
            .map_err(Into::into)
    }),
    ("put_publication chunked", |store, value| {
        block_on(store.put_publication(&[], &[ContentItem::new(value, None)])).map(drop)
    }),
    ("streamed chunked finish", publish_streamed_chunked),
];

#[cfg(target_os = "macos")]
fn with_live_loose_intent<T>(
    store: &PackedObjectStore,
    value: VerifiedContent<&[u8]>,
    write: impl FnOnce() -> Result<(), ContentStoreError> + Send,
    peer: impl FnOnce() -> T,
) -> T {
    use std::{sync::mpsc, thread};

    const STUCK: Duration = Duration::from_secs(30);
    let key = *value.id().as_bytes();
    thread::scope(|scope| {
        let (renamed, reached) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        let owner = scope.spawn(move || {
            store.engine.writing_loose(
                LooseKind::Content,
                &[key],
                |error| content_catalog_error(value.id(), error),
                || {
                    write()?;
                    // The real write installed the leaf. Keep the admission live,
                    // but do not take the catalog lock for terminal settlement yet.
                    renamed.send(()).unwrap();
                    release.recv_timeout(STUCK).map_err(io::Error::other)?;
                    Ok(())
                },
            )
        });
        // Scope-local sender drops on unwind, releasing the owner's receive
        // before thread::scope tries to join it. The timeout bounds a stuck peer.
        reached
            .recv_timeout(STUCK)
            .expect("owner did not rename its loose leaf");
        assert_only_pending_leaf(store, key);
        assert_diagnostic_visibility(store, value);
        let outcome = peer();
        assert_only_pending_leaf(store, key);
        resume.send(()).unwrap();
        let added = owner.join().unwrap().unwrap();
        let path = store.engine.loose.path(LooseKind::Content, &key);
        assert_eq!(added, [(key, fs::metadata(path).unwrap().len())]);
        let catalog = store.catalog().unwrap();
        assert!(catalog.pending_loose().unwrap().is_empty());
        assert!(
            catalog
                .loose_ids(LooseKind::Content)
                .unwrap()
                .contains(&key)
        );
        outcome
    })
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_pending_ack_live_hinted() {
    let dir = tempfile::tempdir().unwrap();
    let base = b"packed base";
    let store =
        PackedObjectStore::create_with_loose_threshold(dir.path().join("store"), base.len())
            .unwrap();
    let base_id = store.content_store().put(base).unwrap();
    let value = VerifiedContent::new(b"loose value with a live owner".as_slice());
    let (pending, atomic_conflict) = with_live_loose_intent(
        &store,
        value,
        || store.engine.content.put_many(&[value], 1),
        || {
            // If a concurrent writer claims the ID after a miss, the later
            // intent must fail the whole batch before writing any leaf.
            let other = VerifiedContent::new(b"a second independent loose leaf".as_slice());
            let content = store.content_store();
            let conflict = content.put_many(&[other, value], 1);
            assert!(!content.observed_contains(other.id()));
            (retry_hinted(&store, value, base_id), conflict)
        },
    );
    assert!(matches!(atomic_conflict, Err(ContentStoreError::Io(error))
        if error.kind() == io::ErrorKind::WouldBlock));
    assert_loose_content_settled(&store, value);
    for (name, result) in retry_hinted(&store, value, base_id) {
        assert!(
            result.is_ok(),
            "{name} refused after the owner settled: {result:?}"
        );
    }
    store.close().unwrap();
    assert!(
        pending.iter().all(|(_, result)| result.is_err()),
        "hinted publication acknowledged a live owner's pending leaf: {pending:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_pending_ack_live_delta_base_falls_back_to_whole() {
    let dir = tempfile::tempdir().unwrap();
    let store =
        PackedObjectStore::create_with_loose_threshold(dir.path().join("store"), 0).unwrap();
    let content = store.content_store();
    let mut bytes = vec![0x61; 64 * 1024];
    let base = VerifiedContent::new(bytes.as_slice());
    let base_id = base.id();
    let mut target = bytes.clone();
    target[32 * 1024] = 0x62;
    let value = VerifiedContent::new(target.as_slice());
    with_live_loose_intent(
        &store,
        base,
        || store.engine.content.put_many(&[base], 1),
        || {
            assert!(
                matches!(content.put_with_base(value, base.id()), Err(ContentStoreError::Io(error))
            if error.kind() == io::ErrorKind::WouldBlock)
            );
            let items = [ContentItem::new(value, Some(base.id()))];
            block_on(store.put_publication(&[], &items)).unwrap();
            let (header, _) = store
                .engine
                .content
                .read_local_raw_envelope(value.id())
                .unwrap();
            assert!(
                !header.codec.is_delta(),
                "published a delta against a pending loose base"
            );
        },
    );
    assert_eq!(content.get(value.id()).unwrap(), target);
    bytes[48 * 1024] = 0x63;
    let control = VerifiedContent::new(bytes.as_slice());
    content.put_with_base(control, base_id).unwrap();
    assert!(
        store
            .engine
            .content
            .read_local_raw_envelope(control.id())
            .unwrap()
            .0
            .codec
            .is_delta()
    );
    drop(content);
    store.close().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_pending_ack_live_chunked_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let store =
        PackedObjectStore::create_with_loose_threshold(dir.path().join("store"), 0).unwrap();
    let content = store.content_store();
    let bytes = vec![0x4b; wheat_core::CHUNKED_CONTENT_THRESHOLD as usize + 1];
    let value = VerifiedContent::new(bytes.as_slice());
    // Build the same envelope as the public adapters, settling the chunks first.
    let envelope = crate::content_stream::chunked_envelope(
        value,
        |piece| {
            if !content.observed_contains(piece.id()) {
                content.put_verified(piece)?;
            }
            Ok(())
        },
        |part| content.put_verified(part),
    )
    .unwrap();
    let pending = with_live_loose_intent(
        &store,
        value,
        || store.engine.content.put_raw_envelope(value.id(), envelope),
        || CHUNKED_ADAPTERS.map(|(name, publish)| (name, publish(&store, value))),
    );
    for (name, publish) in CHUNKED_ADAPTERS {
        publish(&store, value).expect(name);
    }
    assert_diagnostic_visibility(&store, value);
    drop(content);
    store.close().unwrap();
    assert!(
        pending.iter().all(|(_, result)| result.is_err()),
        "acknowledged a live owner's pending chunk manifest: {pending:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_pending_ack_live_chunk_dependency() {
    let bytes = vec![0x4b; wheat_core::CHUNKED_CONTENT_THRESHOLD as usize + 1];
    let value = VerifiedContent::new(bytes.as_slice());
    let chunk = VerifiedContent::new(crate::chunker::chunks_of(value.bytes()).next().unwrap());
    // Each adapter gets a fresh manifest ID in its own store. A false ack by
    // one adapter must not leave a manifest that changes the next adapter's path.
    let outcomes = CHUNKED_ADAPTERS.map(|(name, publish)| {
        let dir = tempfile::tempdir().unwrap();
        let store =
            PackedObjectStore::create_with_loose_threshold(dir.path().join("store"), 0).unwrap();
        let content = store.content_store();
        // Only one dependency is unsettled. Its ID can appear more than once.
        crate::content_stream::chunked_envelope(
            value,
            |other| {
                if other.id() != chunk.id() && !content.observed_contains(other.id()) {
                    content.put_verified(other)?;
                }
                Ok(())
            },
            |part| content.put_verified(part),
        )
        .unwrap();
        let (result, manifest_visible) = with_live_loose_intent(
            &store,
            chunk,
            || store.engine.content.put_many(&[chunk], 1),
            || {
                assert!(!content.observed_contains(value.id()));
                let result = publish(&store, value);
                (result, content.observed_contains(value.id()))
            },
        );
        assert_diagnostic_visibility(&store, chunk);
        publish(&store, value).expect(name);
        assert_diagnostic_visibility(&store, value);
        drop(content);
        store.close().unwrap();
        (name, result, manifest_visible)
    });
    assert!(
        outcomes
            .iter()
            .all(|(_, result, visible)| result.is_err() && !visible),
        "published a chunk manifest over a live owner's pending dependency: {outcomes:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_add_retains_ownership_and_settles_under_wal_pressure() {
    let root = tempfile::tempdir().unwrap();
    let seed = b"packed seed";
    let value = VerifiedContent::new(b"new content above the loose threshold".as_slice());
    let storage = root.path().join("store");
    let store = PackedObjectStore::create_with_loose_threshold(&storage, seed.len()).unwrap();
    let content = store.content_store();
    content.put(seed).unwrap();
    assert_eq!(store.stored_bytes().unwrap().loose_content, 0);
    let (reader, wal, limit) = store
        .test_catalog()
        .unwrap()
        .test_pin_wal_at_high_water(&storage.join("packed"));
    let reader_loose_rows = || -> u64 {
        reader
            .query_row("SELECT count(*) FROM loose_file", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(reader_loose_rows(), 0);

    let id = value.id();
    let key = *id.as_bytes();
    let loose = store.engine.loose.path(LooseKind::Content, &key);
    let items = [ContentItem::new(value, None)];
    let put = || block_on(store.put_publication(&[], &items));
    let assert_settled = || {
        let catalog = store.catalog().unwrap();
        assert!(
            catalog.pending_loose().unwrap().is_empty(),
            "published file left falsely pending"
        );
        assert_eq!(catalog.loose_ids(LooseKind::Content).unwrap(), [key]);
        let physical_len = std::fs::metadata(&loose).unwrap().len();
        assert_eq!(catalog.loose_bytes().unwrap().content, physical_len);
        drop(catalog);
        assert_eq!(content.get(id).unwrap(), value.bytes());
        physical_len
    };

    let first = put();
    let wal_len = std::fs::metadata(&wal).unwrap().len();
    assert!(wal_len > limit, "the new intent did not cross high water");
    assert_eq!(reader_loose_rows(), 0);
    let added = first
        .expect("the admitted loose write must return its committed outcome")
        .content;
    assert_settled();

    let later = ContentItem::new(
        VerifiedContent::new(b"independent loose content".as_slice()),
        None,
    );
    // New work is rejected by the publication admission, before entering
    // the content adapter (which would map the same error differently).
    let busy =
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None);
    assert!(matches!(
        block_on(store.put_publication(&[], &[later])),
        Err(RepositoryStoreError::Objects(ObjectStoreError::Backend(error)))
            if error == busy.to_string()
    ));
    assert!(!content.observed_contains(later.id()));
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), wal_len);

    reader.execute_batch("COMMIT").unwrap();
    drop(reader);
    assert_eq!(
        put().expect("retry on the same store"),
        StoredWrite::default()
    );
    let physical_len = assert_settled();
    assert_eq!(
        added,
        [(id, physical_len)],
        "lost or duplicated the added-file owner"
    );
    assert_eq!(store.stored_bytes().unwrap().loose_content, physical_len);
    drop(content);
    store.close().unwrap();
}

#[test]
fn packed_loose_install_does_not_write_before_the_sqlite_intent_barrier() {
    const SITE: &str = "packed.loose-intent.after-commit";
    let verified = [VerifiedContent::new(
        b"requires a durable pending row".as_slice(),
    )];
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("store");
    let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
    let content = store.content_store();
    let key = *verified[0].id().as_bytes();
    let loose = store.engine.loose.path(LooseKind::Content, &key);
    let run = || content.put_many(&verified, 1);
    let (failed, observed) = capture_named(SITE, run);
    assert!(observed.contains(&SITE));
    assert!(matches!(failed, Err(ContentStoreError::Io(error))
        if error.to_string().contains(SITE)));
    assert!(
        !loose.exists(),
        "loose payload was installed before its intent settled"
    );
    assert_eq!(
        store.catalog().unwrap().pending_loose().unwrap(),
        [(LooseKind::Content, key)]
    );
    #[cfg(target_os = "macos")]
    {
        assert_loose_retry_refused(&store, verified[0]);
        assert!(!loose.exists());
        drop(content);
        assert!(matches!(store.close(), Err(ObjectStoreError::Integrity(_))));
        let reopened = PackedObjectStore::open_with_loose_threshold(&storage, 0).unwrap();
        assert!(!loose.exists());
        assert!(
            reopened
                .catalog()
                .unwrap()
                .pending_loose()
                .unwrap()
                .is_empty()
        );
        assert_eq!(reopened.stored_bytes().unwrap().loose_content, 0);
        let retry_items = [ContentItem::new(verified[0], None)];
        let added = block_on(reopened.put_publication(&[], &retry_items)).unwrap();
        assert_eq!(
            added.content,
            [(verified[0].id(), fs::metadata(&loose).unwrap().len())]
        );
        assert_loose_content_settled(&reopened, verified[0]);
        reopened.close().unwrap();
    }
    #[cfg(not(target_os = "macos"))]
    {
        // Stock SQLite can replay the intent barrier on the same handle.
        let (failed_again, observed) = capture_named(SITE, run);
        assert!(observed.contains(&SITE));
        assert!(matches!(failed_again, Err(ContentStoreError::Io(error))
            if error.to_string().contains(SITE)));
        assert!(!loose.exists());
        run().unwrap();
        assert!(loose.exists());
        drop(content);
        store.close().unwrap();
        let reopened = PackedObjectStore::open(&storage).unwrap();
        assert!(
            reopened
                .catalog()
                .unwrap()
                .pending_loose()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reopened.content_store().get(verified[0].id()).unwrap(),
            verified[0].bytes()
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_intent_post_commit_wal_error_refuses_retry_and_close() {
    const SITE: &str = "packed.locator.wal-high-water";
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("store");
    let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
    store.test_catalog().unwrap().test_set_wal_high_water(0);
    let value = VerifiedContent::new(b"loose intent committed before WAL housekeeping".as_slice());
    let key = *value.id().as_bytes();
    let loose = store.engine.loose.path(LooseKind::Content, &key);
    let items = [ContentItem::new(value, None)];
    let put = || block_on(store.put_publication(&[], &items));
    let (result, observed) = capture_named(SITE, put);
    assert!(observed.contains(&SITE));
    assert!(
        matches!(result, Err(RepositoryStoreError::Content(ContentStoreError::Io(ref error)))
        if error.to_string().contains(SITE)),
        "the non-BUSY error must escape: {result:?}"
    );
    assert!(!loose.exists());
    assert_loose_retry_refused(&store, value);
    assert!(
        !loose.exists(),
        "retry must not install an unaccounted file"
    );
    assert!(matches!(store.close(), Err(ObjectStoreError::Integrity(_))));

    let reopened = PackedObjectStore::open_with_loose_threshold(&storage, 0).unwrap();
    assert!(!loose.exists());
    assert!(
        reopened
            .catalog()
            .unwrap()
            .pending_loose()
            .unwrap()
            .is_empty()
    );
    assert_eq!(reopened.stored_bytes().unwrap().loose_content, 0);
    let added = block_on(reopened.put_publication(&[], &items)).unwrap();
    assert_eq!(
        added.content,
        [(value.id(), fs::metadata(loose).unwrap().len())]
    );
    assert_loose_content_settled(&reopened, value);
    reopened.close().unwrap();
}

#[test]
fn packed_loose_removal_does_not_authorize_unlink_before_the_sqlite_intent_barrier() {
    const SITE: &str = "packed.loose-intent.after-commit";
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("store");
    let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
    let content = store.content_store();
    let id = content
        .put(b"pending removal must not lose a loose file")
        .unwrap();
    let key = *id.as_bytes();
    let loose = store.engine.loose.path(LooseKind::Content, &key);
    let run = || {
        let mut catalog = store.catalog().unwrap();
        catalog.prepare_write()?;
        let mut retirement = catalog.track_loose_retirement()?;
        catalog.intend_loose_removals(LooseKind::Content, &[key], &mut retirement)
    };
    let (failed, observed) = capture_named(SITE, run);
    assert!(observed.contains(&SITE));
    assert!(failed.unwrap_err().to_string().contains(SITE));
    assert!(loose.exists());
    assert_eq!(
        store.catalog().unwrap().pending_loose().unwrap(),
        [(LooseKind::Content, key)]
    );
    #[cfg(target_os = "macos")]
    {
        assert_pending_loose_content(&store, key);
        let retry = run();
        assert!(retry.is_err(), "removal retry must refuse: {retry:?}");
        let continuation = store.catalog().unwrap().track_loose_retirement();
        assert!(matches!(&continuation, Err(CatalogError::Poisoned)));
        assert_loose_retry_refused(
            &store,
            VerifiedContent::new(b"pending removal must not lose a loose file".as_slice()),
        );
        assert!(loose.exists());
    }
    drop(content);
    #[cfg(target_os = "macos")]
    assert!(matches!(store.close(), Err(ObjectStoreError::Integrity(_))));
    #[cfg(not(target_os = "macos"))]
    store.close().unwrap();
    let reopened = PackedObjectStore::open(&storage).unwrap();
    assert!(
        reopened
            .catalog()
            .unwrap()
            .pending_loose()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        reopened.content_store().get(id).unwrap(),
        b"pending removal must not lose a loose file"
    );
    assert_eq!(
        reopened.stored_bytes().unwrap().loose_content,
        fs::metadata(loose).unwrap().len()
    );
    reopened.close().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_native_wal_sync_failure_does_not_authorize_install() {
    const WAL: &str = "sqlite.strict.wal.device-sync";
    let input = [VerifiedContent::new(
        b"a loose payload with a checked WAL boundary".as_slice(),
    )];
    let probe = tempfile::tempdir().unwrap();
    let p = PackedObjectStore::create_with_loose_threshold(probe.path().join("store"), 0).unwrap();
    let (result, sites) = capture(None, || p.content_store().put_many(&input, 1));
    result.unwrap();
    let cut = sites
        .iter()
        .position(|&site| site == WAL)
        .expect("loose intent did not reach the strict WAL VFS");
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("store");
    let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
    let key = *input[0].id().as_bytes();
    let loose = store.engine.loose.path(LooseKind::Content, &key);
    let (result, sites) = capture(Some(cut), || store.content_store().put_many(&input, 1));
    assert_eq!(sites.get(cut), Some(&WAL));
    assert!(result.is_err());
    assert!(!loose.exists());
    assert!(
        store.content_store().put_many(&input, 1).is_err(),
        "poisoned locator accepted a retry"
    );
    assert!(!loose.exists());
    assert!(store.close().is_err());
    let reopened = PackedObjectStore::open_with_loose_threshold(&storage, 0).unwrap();
    reopened.content_store().put_many(&input, 1).unwrap();
    assert_eq!(
        reopened.content_store().get(input[0].id()).unwrap(),
        input[0].bytes()
    );
    assert!(
        reopened
            .catalog()
            .unwrap()
            .pending_loose()
            .unwrap()
            .is_empty()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_missing_locator_does_not_rebuild_a_loose_only_store() {
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("store");
    let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
    let bytes = b"no packed frame or head proves this loose-only store is established";
    let key = *store.content_store().put(bytes).unwrap().as_bytes();
    let loose = store.engine.loose.path(LooseKind::Content, &key);
    let before = fs::read(&loose).unwrap();
    store.close().unwrap();
    let locator = storage
        .join("packed")
        .join(crate::packed::catalog::LOCATOR_FILE);
    fs::remove_file(&locator).unwrap();
    assert!(PackedObjectStore::open_with_loose_threshold(&storage, 0).is_err());
    assert!(!locator.exists());
    assert_eq!(fs::read(loose).unwrap(), before);
}

#[tokio::test]
async fn full_publication_verification_batches_packed_catalog_admission() {
    use wheat_core::{FileKind, FileValue, ViewLabelManifestRecord};

    const RECORDS: usize = 4_097; // Include a final partial block.
    const MIN_RECORDS_PER_ADMISSION: usize = 32;

    let root = tempfile::tempdir().unwrap();
    let (store, trace) = PackedObjectStore::create_traced(root.path().join("store")).unwrap();
    let content = store.content_store();
    let heads = LocalPublicationStore::new(root.path().join("head"));
    let payloads: Vec<_> = (0..RECORDS).map(|n| format!("{n:08}")).collect();
    let batch: Vec<_> = payloads
        .iter()
        .map(|text| VerifiedContent::new(text.as_bytes()))
        .collect();
    content.put_many(&batch, 1).unwrap();
    assert_eq!(trace.snapshot().unwrap().durable_appends, 1);
    assert_eq!(
        store.catalog().unwrap().packed_content_ids().unwrap().len(),
        RECORDS
    );

    let tree: Tree = batch
        .iter()
        .enumerate()
        .map(|(index, value)| {
            (
                format!("file-{index:04x}"),
                FileValue {
                    content: value.id(),
                    kind: FileKind::Regular,
                },
            )
        })
        .collect();
    let publisher = RepositoryPublisher::new(&store, &content, &heads);
    let closure = publisher.prepare(&Repository::new(tree)).await.unwrap();
    assert_eq!(closure.required_content.len(), RECORDS);
    let envelope = publisher
        .stage_envelope(
            closure.state.id,
            &ViewLabelManifestRecord {
                labels: Default::default(),
            },
        )
        .await
        .unwrap();

    // Count only the checked verifier, not the fixture's writes or its diagnostic
    // verification. Take both snapshots without holding the lock over an await.
    let before = store.catalog().unwrap().test_prepare_write_calls();
    let checked = RepositoryReader::new(&store, &content)
        .validate_envelope_for_publication(envelope, |_| {})
        .await
        .unwrap();
    let admissions = store.catalog().unwrap().test_prepare_write_calls() - before;
    assert_eq!(checked.state, closure.state.id);
    let budget = RECORDS.div_ceil(MIN_RECORDS_PER_ADMISSION);
    assert!(
        admissions <= budget,
        "full publication verification of {RECORDS} packed records called prepare_write {admissions} times (budget: {budget})"
    );

    drop(content);
    store.close().unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn full_publication_reads_large_manifest_payloads_without_catalog_writer() {
    use std::{cell::Cell, rc::Rc};
    use wheat_core::{
        ContentChunkManifestRecord, ContentChunkRecord, ContentManifestEntries, FileKind,
        FileValue, MIN_CONTENT_CHUNK_BYTES, ViewLabelManifestRecord,
    };

    const CHUNKS: usize = 33;
    const CHUNK_BYTES: usize = MIN_CONTENT_CHUNK_BYTES as usize;

    let root = tempfile::tempdir().unwrap();
    let (store, trace) = PackedObjectStore::create_traced(root.path().join("store")).unwrap();
    let content = store.content_store();
    let heads = LocalPublicationStore::new(root.path().join("head"));

    // Fix the chunk boundaries and use unique pieces so deduplication cannot
    // shrink the workload. These 1 MiB pieces and their manifest are all loose.
    let mut bytes = vec![0xa5; CHUNKS * CHUNK_BYTES];
    for (index, chunk) in bytes
        .as_chunks_mut::<CHUNK_BYTES>()
        .0
        .iter_mut()
        .enumerate()
    {
        chunk[0] = u8::try_from(index).unwrap();
    }
    let id = ContentId::of(&bytes);
    let pieces: Vec<_> = bytes
        .as_chunks::<CHUNK_BYTES>()
        .0
        .iter()
        .map(|chunk| VerifiedContent::new(chunk.as_slice()))
        .collect();
    content.put_many(&pieces, 1).unwrap();
    let manifest = ContentChunkManifestRecord {
        logical_length: bytes.len() as u64,
        entries: ContentManifestEntries::Chunks(
            pieces
                .iter()
                .map(|piece| ContentChunkRecord {
                    id: piece.id(),
                    length: MIN_CONTENT_CHUNK_BYTES,
                })
                .collect(),
        ),
    };
    manifest.validate().unwrap();
    let payload = crate::codec::encode_chunked_envelope(&manifest).unwrap();
    content.put_chunk_manifest(id, payload).unwrap();
    drop(pieces);
    drop(bytes);
    {
        let mut catalog = store.catalog().unwrap();
        assert!(catalog.pending_loose().unwrap().is_empty());
        assert_eq!(
            catalog.loose_ids(LooseKind::Content).unwrap().len(),
            CHUNKS + 1
        );
        assert!(catalog.packed_content_ids().unwrap().is_empty());
    }

    let publisher = RepositoryPublisher::new(&store, &content, &heads);
    let closure = publisher
        .prepare(&Repository::new(Tree::from([(
            "large-file".into(),
            FileValue {
                content: id,
                kind: FileKind::Regular,
            },
        )])))
        .await
        .unwrap();
    assert_eq!(closure.required_content.len(), 1);
    assert!(closure.required_content.contains(&id));
    let envelope = publisher
        .stage_envelope(
            closure.state.id,
            &ViewLabelManifestRecord {
                labels: Default::default(),
            },
        )
        .await
        .unwrap();

    // Observe only the checked validation's payload gets. There is no other
    // user of this store; try_lock distinguishes an exclusive hold without
    // racing a contender or using elapsed time as a proxy.
    let observed = Rc::new(Cell::new((0_usize, 0_usize)));
    let before = trace.snapshot().unwrap().content_gets;
    let reader = RepositoryReader::new(&store, &content);
    let checked = crate::packed::trace::test_content_reads::capture(
        {
            let store = store.clone();
            let observed = Rc::clone(&observed);
            move |work| {
                if !matches!(
                    work,
                    crate::packed::trace::test_content_reads::ReadWork::Payload
                ) {
                    return;
                }
                let (reads, held) = observed.get();
                let writer_held = store.engine.catalog.test_writer_held();
                observed.set((reads + 1, held + usize::from(writer_held)));
            }
        },
        reader.validate_envelope_for_publication(envelope, |_| {}),
    )
    .await
    .unwrap();
    assert_eq!(checked.state, closure.state.id);
    let total = trace.snapshot().unwrap().content_gets - before;
    let (reads, held) = observed.get();
    assert_eq!(total, (CHUNKS + 1) as u64, "read root and every chunk once");
    assert_eq!(reads as u64, total, "observed each payload read");

    drop(content);
    store.close().unwrap();
    assert_eq!(
        held, 0,
        "{held} of {reads} loose payload reads ran inside the packed catalog writer hold"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn checked_content_authenticates_cold_sealed_segment_without_catalog_writer() {
    use crate::packed::trace::test_content_reads::{ReadWork, capture};
    use std::{cell::Cell, rc::Rc};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("store");
    let store = PackedObjectStore::create(&path).unwrap();
    let id = store.content_store().put(b"small packed content").unwrap();
    store.catalog().unwrap().test_seal_active().unwrap();
    store.close().unwrap();

    let store = PackedObjectStore::open(&path).unwrap();
    assert_eq!(store.catalog().unwrap().test_sealed_authentications(), 0);
    let calls = Rc::new(Cell::new((0, false)));
    let checked = capture(
        {
            let store = store.clone();
            let calls = Rc::clone(&calls);
            move |work| {
                if matches!(work, ReadWork::SealedAuthentication) {
                    let (count, held) = calls.get();
                    calls.set((count + 1, held || store.engine.catalog.test_writer_held()));
                }
            }
        },
        async {
            let mut proven = HashSet::new();
            store
                .engine
                .settled()
                .unwrap()
                .verify_content_block(&[id], &mut proven)
                .unwrap();
            proven.contains(&id)
        },
    )
    .await;
    assert!(checked);
    assert_eq!(
        calls.get(),
        (1, false),
        "authenticate the cold pack outside the writer"
    );
    store.close().unwrap();
}

// These probes run with no competing users of the store. Record work inline in
// the reader rather than measuring admission time or probing after it returns.
async fn observe_structural_reads(
    store: &PackedObjectStore,
    records: &[(ObjectId, Vec<u8>)],
) -> Vec<(crate::packed::trace::test_content_reads::ReadWork, bool)> {
    use crate::packed::trace::test_content_reads::capture;
    use std::{cell::RefCell, rc::Rc};

    let observed = Rc::new(RefCell::new(Vec::new()));
    capture(
        {
            let store = store.clone();
            let observed = Rc::clone(&observed);
            move |work| {
                let writer_held = store.engine.catalog.test_writer_held();
                observed.borrow_mut().push((work, writer_held));
            }
        },
        async {
            for (id, bytes) in records {
                let got = crate::StructuralPublicationStore::get_admitted(store, *id)
                    .await
                    .unwrap();
                assert_eq!(got.id, *id);
                assert_eq!(got.kind, ObjectKind::Tree);
                assert_eq!(&got.canonical_bytes[..], bytes.as_slice());
            }
        },
    )
    .await;
    Rc::try_unwrap(observed).unwrap().into_inner()
}

#[tokio::test(flavor = "current_thread")]
async fn structural_admission_verifies_active_metadata_without_catalog_writer() {
    use crate::packed::trace::test_content_reads::ReadWork;

    let root = tempfile::tempdir().unwrap();
    let store = PackedObjectStore::create(root.path().join("store")).unwrap();
    let record = object("active structural metadata");
    store.put_if_absent(record.0, &record.1).await.unwrap();
    let bytes = record.1.len();

    let observed = observe_structural_reads(&store, &[record]).await;
    store.close().unwrap();
    assert_eq!(
        observed,
        [
            (ReadWork::SegmentRangeRead, false),
            (ReadWork::WholePayloadDecode(bytes as u64), false),
            (ReadWork::PackedMetadataVerify(bytes), false),
        ],
        "decode, hash and validate the active packed object exactly once, outside the writer"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn structural_admission_reads_and_verifies_sealed_metadata_without_catalog_writer() {
    use crate::packed::trace::test_content_reads::ReadWork;

    let root = tempfile::tempdir().unwrap();
    let store = PackedObjectStore::create(root.path().join("store")).unwrap();
    let records = [
        object("sealed structural one"),
        object("sealed structural two"),
    ];
    assert!(
        records
            .iter()
            .all(|(_, bytes)| bytes.len() < crate::codec::RAW_THRESHOLD)
    );
    store.put_batch(&records, 1).await.unwrap();
    // This leaves an authenticated reader with an empty decompressed block
    // cache. These two small records share one sealed block.
    store.catalog().unwrap().test_seal_active().unwrap();

    let observed = observe_structural_reads(&store, &records).await;
    store.close().unwrap();
    assert_eq!(
        observed,
        [
            (ReadWork::SegmentRangeRead, false),
            (
                ReadWork::MetadataBlockDecode(records[0].1.len() + records[1].1.len()),
                false,
            ),
            (ReadWork::PackedMetadataVerify(records[0].1.len()), false),
            (ReadWork::PackedMetadataVerify(records[1].1.len()), false),
        ],
        "read/decode one shared block and hash each admitted record outside the writer"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn structural_admission_decodes_settled_loose_metadata_without_catalog_writer() {
    use crate::packed::trace::test_content_reads::ReadWork;

    let root = tempfile::tempdir().unwrap();
    let store =
        PackedObjectStore::create_with_loose_threshold(root.path().join("store"), 0).unwrap();
    let record = object("settled loose structural metadata");
    store.put_if_absent(record.0, &record.1).await.unwrap();
    assert!(
        store
            .catalog()
            .unwrap()
            .settled_loose(LooseKind::Object, record.0.as_bytes())
            .unwrap()
    );
    let path = store
        .engine
        .loose
        .path(LooseKind::Object, record.0.as_bytes());
    let physical_length = fs::metadata(path).unwrap().len();
    let logical_length = record.1.len() as u64;

    let observed = observe_structural_reads(&store, &[record]).await;
    store.close().unwrap();
    assert_eq!(
        observed,
        [
            (ReadWork::LooseMetadataDecode(physical_length), false),
            (ReadWork::WholePayloadDecode(logical_length), false),
        ],
        "read/decode the settled loose file exactly once, outside the writer"
    );
}

/// What a deferred writer left in the page cache is not durable because a later
/// handle was opened with another policy.
#[test]
fn durable_reopen_cannot_vouch_for_what_a_deferred_writer_left() {
    const SETTLE: &str = if cfg!(target_os = "macos") {
        "durability.fsync"
    } else {
        "durability.stage-filesystem-sync"
    };
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("store");
    let (id, bytes) = object("written by a deferred store");
    let writer = PackedObjectStore::open_deferred(&path).unwrap();
    block_on(writer.put_if_absent(id, &bytes)).unwrap();
    let content = writer.content_store().put(CONTENT).unwrap();
    writer.close().unwrap();

    let (reopened, sites) = capture_named(SETTLE, || PackedObjectStore::open(&path));
    if let Ok(store) = reopened {
        let admitted = block_on(crate::StructuralPublicationStore::get_admitted(&store, id));
        let proven = store.content_store().prove_present(content);
        panic!(
            "a store that never synced was opened as durable: admitted {}, proven {}: {sites:?}",
            admitted.is_ok(),
            proven.is_ok_and(|proof| proof.is_some()),
        );
    }

    // The refusal left the root as provisional as it was; a sync that works settles it.
    let (store, sites) = capture(None, || PackedObjectStore::open(&path));
    let store = store.unwrap();
    assert!(sites.contains(&SETTLE), "{sites:?}");
    block_on(crate::StructuralPublicationStore::get_admitted(&store, id)).unwrap();
    assert!(
        store
            .content_store()
            .prove_present(content)
            .unwrap()
            .is_some()
    );
    store.close().unwrap();

    let (store, sites) = capture(None, || PackedObjectStore::open(&path));
    store.unwrap().close().unwrap();
    assert!(!sites.contains(&SETTLE), "settled once: {sites:?}");
}

/// Syncing a stage settles the deferred store in it. One that is still open, or
/// whose sync failed, stays provisional.
#[test]
fn only_a_synced_closed_stage_settles_its_deferred_store() {
    use crate::packed::settlement::PROVISIONAL_FILE;
    const SETTLE: &str = if cfg!(target_os = "macos") {
        "durability.fsync"
    } else {
        "durability.stage-filesystem-sync"
    };
    let root = tempfile::tempdir().unwrap();
    let pending = crate::RepositoryDirectory::new(root.path().join("repository"))
        .begin_create()
        .unwrap();
    let storage = pending.directory().storage();
    let marker = storage.join("packed").join(PROVISIONAL_FILE);
    let writer = PackedObjectStore::open_deferred(&storage).unwrap();
    let content = writer.content_store().put(CONTENT).unwrap();
    assert!(marker.is_file(), "marked before anything is written");

    let open = pending.sync_stage().unwrap_err();
    assert_eq!(open.kind(), io::ErrorKind::ResourceBusy);
    assert!(marker.is_file());
    writer.close().unwrap();

    let (synced, sites) = capture_named(SETTLE, || pending.sync_stage());
    assert!(synced.is_err(), "{sites:?}");
    assert!(marker.is_file());

    pending.sync_stage().unwrap();
    assert!(!marker.exists());
    let (store, sites) = capture(None, || PackedObjectStore::open(&storage));
    let store = store.unwrap();
    assert!(!sites.contains(&SETTLE), "settled twice: {sites:?}");
    assert!(
        store
            .content_store()
            .prove_present(content)
            .unwrap()
            .is_some()
    );
    store.close().unwrap();
}

/// The files of a copy were written without a sync, whatever its source was.
#[tokio::test(flavor = "current_thread")]
async fn a_reconstructed_copy_is_provisional_until_it_is_synced() {
    use crate::{packed::settlement::PROVISIONAL_FILE, repository_directory::OwnedCopyStorage};
    let root = tempfile::tempdir().unwrap();
    let source = crate::RepositoryDirectory::new(root.path().join("source"));
    source.create_empty("main").await.unwrap();
    let pending = crate::RepositoryDirectory::new(root.path().join("copy"))
        .begin_create()
        .unwrap();
    let copied = OwnedCopyStorage::create(&pending).unwrap();
    let mut inventory = Vec::new();
    for file in source.files().unwrap() {
        let Ok(relative) = file.path.strip_prefix("storage") else {
            continue;
        };
        let target = copied.path().join(relative);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let bytes = std::fs::read(source.root().join(&file.path)).unwrap();
        std::fs::write(&target, &bytes).unwrap();
        inventory.push((
            relative.to_path_buf(),
            file.len,
            *blake3::hash(&bytes).as_bytes(),
        ));
    }
    PackedObjectStore::reconstruct_staged_locator(
        &copied,
        inventory
            .iter()
            .map(|(path, length, digest)| (path.as_path(), *length, *digest)),
    )
    .unwrap();
    let marker = copied.path().join("packed").join(PROVISIONAL_FILE);
    assert!(marker.is_file());
    pending.sync_stage().unwrap();
    assert!(!marker.exists());
}

/// Admission takes the locator at its word or refuses: it neither searches the
/// segments for a record nor rebuilds the locator while it holds the writer.
#[tokio::test(flavor = "current_thread")]
async fn structural_admission_refuses_a_damaged_locator_without_repairing_it() {
    let root = tempfile::tempdir().unwrap();
    let store = PackedObjectStore::create(root.path().join("store")).unwrap();
    let (id, bytes) = object("sealed behind a damaged locator");
    store.put_if_absent(id, &bytes).await.unwrap();
    store.catalog().unwrap().test_seal_active().unwrap();

    for (damage, missing) in [
        ("UPDATE locator SET offset=offset+1", false),
        ("DELETE FROM locator", true),
    ] {
        assert_eq!(
            store
                .catalog()
                .unwrap()
                .test_damage_locator(damage)
                .unwrap(),
            1
        );
        // Twice: a first refusal that repaired the row would let the second in.
        for _ in 0..2 {
            let refused = crate::StructuralPublicationStore::get_admitted(&store, id).await;
            match refused {
                Err(ObjectStoreError::Missing(absent)) if missing => assert_eq!(absent, id),
                Err(ObjectStoreError::Integrity(_)) if !missing => (),
                other => panic!("{damage}: {other:?}"),
            }
        }
        // The diagnostic read does repair, after which admission succeeds.
        assert_eq!(&store.get(id).await.unwrap().canonical_bytes[..], &bytes);
        crate::StructuralPublicationStore::get_admitted(&store, id)
            .await
            .unwrap();
    }
    store.close().unwrap();
}

/// The file is whole and an ordinary read finds it, but its writer has not yet
/// said that it is durable.
#[tokio::test]
async fn structural_admission_refuses_a_loose_file_whose_row_is_pending() {
    let root = tempfile::tempdir().unwrap();
    let store = PackedObjectStore::create(root.path().join("store")).unwrap();
    let (id, bytes) = object("written but not settled");
    let (mut admission, recorded) = store
        .engine
        .intend_loose_writes(LooseKind::Object, &[*id.as_bytes()])
        .unwrap();
    store
        .engine
        .objects
        .put_if_absent(id, &bytes)
        .await
        .unwrap();

    assert_eq!(&store.get(id).await.unwrap().canonical_bytes[..], &bytes);
    let refused = crate::StructuralPublicationStore::get_admitted(&store, id).await;
    assert!(
        matches!(&refused, Err(ObjectStoreError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock),
        "{refused:?}"
    );

    store
        .engine
        .settle_loose(LooseKind::Object, &recorded)
        .unwrap();
    admission.finish();
    crate::StructuralPublicationStore::get_admitted(&store, id)
        .await
        .unwrap();
    store.close().unwrap();
}

/// Publishes a one-file repository and repacks it, running `between` after the
/// publication and before the repack replaces the segments.
async fn repack_published(
    store: &PackedObjectStore,
    head_root: &std::path::Path,
    file: &[u8],
    between: impl AsyncFnOnce(),
) -> ContentId {
    let content = store.content_store();
    let head = LocalPublicationStore::new(head_root);
    let id = content.put(file).unwrap();
    let tree = wheat_core::Tree::from([(
        "payload".into(),
        wheat_core::FileValue {
            content: id,
            kind: wheat_core::FileKind::Regular,
        },
    )]);
    crate::RepositoryPublisher::new(store, &content, &head)
        .initialize(&wheat_core::Repository::new(tree))
        .await
        .unwrap();
    let plan = store
        .plan_repack(&head, RepackOptions::default())
        .await
        .unwrap();
    between().await;
    store.execute_repack(&head, plan).unwrap();
    id
}

#[tokio::test(flavor = "current_thread")]
async fn structural_admission_does_not_span_a_repack() {
    let root = tempfile::tempdir().unwrap();
    let store = PackedObjectStore::create(root.path().join("store")).unwrap();
    let (id, bytes) = object("read before and after a repack");
    store.put_if_absent(id, &bytes).await.unwrap();

    let authority: &dyn crate::StructuralPublicationStore = &store;
    let early = authority.begin_admission().unwrap();
    let idle = authority.begin_admission().unwrap();
    repack_published(&store, &root.path().join("head"), b"payload", async || {
        early.get(id).await.unwrap();
        early.finish().unwrap();
    })
    .await;

    let changed = |result: Result<(), ObjectStoreError>| {
        assert!(
            matches!(&result, Err(ObjectStoreError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock),
            "{result:?}"
        );
    };
    changed(early.get(id).await.map(drop));
    changed(early.finish());
    // One that had read nothing yet is bound to what it reads now.
    idle.finish().unwrap();
    idle.get(id).await.unwrap();
    idle.finish().unwrap();
    drop((early, idle));
    store.close().unwrap();
}

/// Collection and loose retirement move the epoch on their own, not only as
/// steps of a repack.
#[tokio::test(flavor = "current_thread")]
async fn structural_admission_does_not_span_a_collection_or_a_loose_retirement() {
    let fixture = SweepFixture::new().await;
    let store = PackedObjectStore::open(fixture.storage()).unwrap();
    let authority: &dyn crate::StructuralPublicationStore = &store;
    let head = fixture.head.into();
    let changed = |result: Result<(), ObjectStoreError>| {
        assert!(
            matches!(&result, Err(ObjectStoreError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock),
            "{result:?}"
        );
    };

    // Retirement records its intent before it unlinks anything.
    let admission = authority.begin_admission().unwrap();
    admission.get(fixture.loose[0]).await.unwrap();
    {
        let mut catalog = store.catalog().unwrap();
        catalog.prepare_write().unwrap();
        let mut retirement = catalog.track_loose_retirement().unwrap();
        let key = *fixture.loose[0].as_bytes();
        let recorded = catalog
            .intend_loose_removals(LooseKind::Object, &[key], &mut retirement)
            .unwrap();
        assert_eq!(recorded, [key]);
    }
    changed(admission.get(head).await.map(drop));
    changed(admission.finish());
    drop(admission);
    // Reopening settles the interrupted retirement; one sweep removes the rest.
    drop(store);
    let store = PackedObjectStore::open(fixture.storage()).unwrap();
    let authority: &dyn crate::StructuralPublicationStore = &store;
    let heads = fixture.heads();
    let sweep = async || {
        let validated = validate_heads(&store, heads.clone()).await.unwrap();
        collect_structure(&store, &validated, &heads, SnapshotLimits::default())
            .await
            .unwrap()
    };
    sweep().await;
    fixture.assert_swept(&store).await;

    // Nothing loose is left: this sweep only replaces the segments.
    let admission = authority.begin_admission().unwrap();
    admission.get(head).await.unwrap();
    assert_eq!(sweep().await.sweep.loose_objects_retired, 0);
    changed(admission.get(head).await.map(drop));
    changed(admission.finish());
    drop(admission);
    authority.get_admitted(head).await.unwrap();
    store.close().unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn checked_content_loads_cold_generation_metadata_without_catalog_writer() {
    use crate::packed::trace::test_content_reads::{ReadWork, capture};
    use std::{cell::RefCell, rc::Rc};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("store");
    let store = PackedObjectStore::create(&path).unwrap();
    let id = repack_published(&store, &root.path().join("head"), b"payload", async || ()).await;
    store.close().unwrap();

    let store = PackedObjectStore::open(&path).unwrap();
    let held = Rc::new(RefCell::new(Vec::new()));
    let proven = capture(
        {
            let store = store.clone();
            let held = Rc::clone(&held);
            move |work| {
                if matches!(work, ReadWork::GenerationMetadataRead) {
                    held.borrow_mut()
                        .push(store.engine.catalog.test_writer_held());
                }
            }
        },
        async {
            let mut proven = HashSet::new();
            store
                .engine
                .settled()
                .unwrap()
                .verify_content_block(&[id], &mut proven)
                .unwrap();
            // Warm now: nothing is loaded again.
            assert!(store.engine.prove_content(id).unwrap());
            proven
        },
    )
    .await;
    assert!(proven.contains(&id));
    assert_eq!(
        *held.borrow(),
        [false, false],
        "load the index and one shard once each, outside the writer"
    );
    store.close().unwrap();
}

/// A window interrupted by cold segments resumes; it does not look up again
/// what it already selected.
#[test]
fn checked_content_window_resumes_after_each_cold_segment() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("store");
    let store = PackedObjectStore::create(&path).unwrap();
    let ids = [&b"one"[..], b"two", b"three", b"four"].map(|bytes| {
        let id = store.content_store().put(bytes).unwrap();
        store.catalog().unwrap().test_seal_active().unwrap();
        id
    });
    store.close().unwrap();

    let (store, trace) = PackedObjectStore::open_traced(&path).unwrap();
    let before = trace.snapshot().unwrap().catalog_gets;
    let mut proven = HashSet::new();
    store
        .engine
        .settled()
        .unwrap()
        .verify_content_block(&ids, &mut proven)
        .unwrap();
    assert_eq!(proven.len(), ids.len());
    assert_eq!(
        trace.snapshot().unwrap().catalog_gets - before,
        2 * ids.len() as u64,
        "one lookup that finds its segment cold and one that selects, per record"
    );
    store.close().unwrap();
}

fn object(name: &str) -> (ObjectId, Vec<u8>) {
    let bytes = DirectoryNode::new([(
        name.to_owned(),
        DirectoryEntry::Directory(TreeId::of_canonical_bytes(b"not a live tree")),
    )])
    .unwrap()
    .canonical_bytes();
    (ObjectId::of_canonical_bytes(&bytes), bytes)
}

struct SweepFixture {
    root: tempfile::TempDir,
    head: RepositoryEnvelopeId,
    packed: ObjectId,
    loose: [ObjectId; 2],
}

impl SweepFixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("store");
        let store = PackedObjectStore::create(&storage).unwrap();
        let heads = LocalPublicationStore::new(root.path().join("repository.head"));
        let content = store.content_store();
        let head = RepositoryPublisher::new(&store, &content, &heads)
            .initialize(&Repository::new(Tree::new()))
            .await
            .unwrap()
            .envelope;
        assert_eq!(content.put(CONTENT).unwrap(), ContentId::of(CONTENT));
        let (packed, bytes) = object("packed garbage");
        store.put_if_absent(packed, &bytes).await.unwrap();
        store.seal().await.unwrap();
        drop(content);
        store.close().unwrap();

        let store = PackedObjectStore::open_with_loose_threshold(&storage, 0).unwrap();
        let mut loose = [packed; 2];
        for (index, name) in ["first loose garbage", "second loose garbage"]
            .into_iter()
            .enumerate()
        {
            let (id, bytes) = object(name);
            store.put_if_absent(id, &bytes).await.unwrap();
            assert!(
                store
                    .engine
                    .loose
                    .path(LooseKind::Object, id.as_bytes())
                    .is_file()
            );
            loose[index] = id;
        }
        assert_ne!(loose[0].as_bytes()[0], loose[1].as_bytes()[0]);
        store.close().unwrap();
        Self {
            root,
            head,
            packed,
            loose,
        }
    }

    fn storage(&self) -> PathBuf {
        self.root.path().join("store")
    }

    async fn assert_live(&self, store: &PackedObjectStore) {
        validate_heads(store, self.heads()).await.unwrap();
        assert_eq!(
            store.content_store().get(ContentId::of(CONTENT)).unwrap(),
            CONTENT
        );
    }

    fn heads(&self) -> PoolHeads<()> {
        [((), self.head)].into_iter().collect()
    }

    async fn assert_swept(&self, store: &PackedObjectStore) {
        self.assert_live(store).await;
        assert_eq!(store.stored_bytes().unwrap().loose_objects, 0);
        assert!(store.catalog().unwrap().pending_loose().unwrap().is_empty());
        for id in [self.packed, self.loose[0], self.loose[1]] {
            assert!(
                matches!(store.get(id).await, Err(ObjectStoreError::Missing(_))),
                "{id}"
            );
        }
    }
}

fn assert_storage_cut(error: &impl fmt::Debug, site: &str) {
    let message = format!("{error:?}");
    // The strict VFS passes SQLite extended statuses over its C ABI; the
    // diagnostic from the injected Rust errno is intentionally not propagated.
    let reported = message.contains("injected publication error")
        || (site.starts_with("sqlite.strict.") || site.starts_with("durability."))
            && message.contains("disk I/O error");
    assert!(reported, "{site} returned {message}");
}

fn assert_reached(baseline: &[&str], sites: &[&str], ordinal: usize) {
    assert_eq!(
        sites.get(..=ordinal),
        baseline.get(..=ordinal),
        "did not reach {ordinal}: {}",
        baseline[ordinal]
    );
}

#[tokio::test]
async fn sweep_returned_error_matrix() {
    let mut baseline = Vec::new();
    let mut failed_pins = Vec::new();
    for ordinal in 0_usize.. {
        let fail_at = if baseline.is_empty() {
            None
        } else {
            Some(ordinal - 1)
        };
        if fail_at == Some(baseline.len()) {
            break;
        }
        let fixture = SweepFixture::new().await;
        let store = PackedObjectStore::open(fixture.storage()).unwrap();
        let pin = store.pin();
        let heads = fixture.heads();
        let validated = validate_heads(&store, heads.clone()).await.unwrap();
        let (result, sites) = capture(fail_at, || {
            block_on(collect_structure(
                &store,
                &validated,
                &heads,
                SnapshotLimits::default(),
            ))
        });
        if let Some(ordinal) = fail_at {
            assert_reached(&baseline, &sites, ordinal);
            let error = result.unwrap_err();
            assert_storage_cut(&error, sites[ordinal]);
        } else {
            result.unwrap();
            assert!(!sites.is_empty());
            eprintln!("sweep boundaries ({}): {sites:?}", sites.len());
            baseline = sites;
        }

        // Pre-sweep readers retain access even when a late cleanup syscall fails.
        // Diagnose pin failures separately from the on-disk recovery assertions.
        let pinned = PinnedObjects::new(store.clone(), Some(pin));
        let poison = store.catalog().unwrap().test_locator_poison();
        for id in [fixture.packed, fixture.loose[0], fixture.loose[1]] {
            if let Err(error) = pinned.get(id).await {
                match &poison {
                    // D7 refuses results from the poisoned live locator.
                    // Loss is still forbidden: reopen checks the same bytes.
                    Some(poison) if matches!(&error, ObjectStoreError::Backend(message) if message.contains(&poison.to_string())) =>
                        {}
                    _ => failed_pins.push((fail_at, fail_at.map(|i| baseline[i]), error)),
                }
            }
        }
        drop(pinned);
        drop(store);

        let reopened = PackedObjectStore::open(fixture.storage())
            .unwrap_or_else(|error| panic!("reopen after {fail_at:?}: {error}"));
        fixture.assert_live(&reopened).await;
        assert!(
            reopened
                .catalog()
                .unwrap()
                .pending_loose()
                .unwrap()
                .is_empty()
        );
        let validated = validate_heads(&reopened, heads.clone()).await.unwrap();
        collect_structure(&reopened, &validated, &heads, SnapshotLimits::default())
            .await
            .unwrap();
        fixture.assert_swept(&reopened).await;
        drop(reopened);
        fixture
            .assert_swept(&PackedObjectStore::open(fixture.storage()).unwrap())
            .await;
    }
    assert!(
        failed_pins.is_empty(),
        "pre-sweep pin lost access: {failed_pins:?}"
    );
}

fn directory_names(path: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn loose_recovery_returned_error_matrix() {
    let run = |fail_at| {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("store");
        let store = PackedObjectStore::create(&storage).unwrap();
        let written = [1; 32];
        let not_written = [2; 32]; // This shard is absent: its parent must be synced instead.
        let path = store.engine.loose.path(LooseKind::Object, &written);
        let temporary = path.with_file_name(format!(".{}.4242.0.tmp", hex::encode(written)));
        let (mut admission, recorded) = store
            .engine
            .intend_loose_writes(LooseKind::Object, &[written, not_written])
            .unwrap();
        assert_eq!(recorded, [written, not_written]);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"present").unwrap();
        fs::write(&temporary, b"interrupted write").unwrap();
        let (outcome, sites) = capture(fail_at, || {
            store
                .engine
                .loose
                .reconcile(&mut store.catalog().unwrap(), Durability::Durable)
        });
        if fail_at.is_some() {
            assert!(
                outcome
                    .unwrap_err()
                    .to_string()
                    .contains("injected publication error")
            );
            assert_eq!(store.catalog().unwrap().pending_loose().unwrap().len(), 2);
        } else {
            outcome.unwrap();
            admission.finish();
        }
        drop(admission);
        drop(store);
        for _ in 0..2 {
            let reopened = PackedObjectStore::open(&storage).unwrap();
            assert_eq!(reopened.stored_bytes().unwrap().loose_objects, 7);
            assert_eq!(fs::read(&path).unwrap(), b"present");
            assert!(!temporary.exists());
            let catalog = reopened.catalog().unwrap();
            assert_eq!(catalog.loose_ids(LooseKind::Object).unwrap(), [written]);
            assert!(catalog.pending_loose().unwrap().is_empty());
        }
        sites
    };
    let baseline = run(None);
    eprintln!(
        "loose recovery boundaries ({}): {baseline:?}",
        baseline.len()
    );
    assert!(!baseline.is_empty());
    for ordinal in 0..baseline.len() {
        assert_reached(&baseline, &run(Some(ordinal)), ordinal);
    }
}

#[tokio::test]
async fn generation_stage_returned_error_matrix() {
    let mut baseline = Vec::new();
    for ordinal in 0_usize.. {
        let fail_at = ordinal.checked_sub(1);
        if fail_at == Some(baseline.len()) {
            break;
        }
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("store");
        let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
        let heads = LocalPublicationStore::new(root.path().join("repository.head"));
        let content = store.content_store();
        let id = content.put(CONTENT).unwrap();
        RepositoryPublisher::new(&store, &content, &heads)
            .initialize(&Repository::new(Tree::new()))
            .await
            .unwrap();
        let plan = store
            .plan_repack(&heads, RepackOptions::default())
            .await
            .unwrap();
        let ContentRepackPlan::Replace(analysis) = plan.prepared_content else {
            panic!("first repack must stage content");
        };
        let prepared = prepare_content_repack(&content, analysis).unwrap();
        let installed = prepared.manifest.generation;
        let (result, sites) = capture(fail_at, || {
            stage_content_generation(&store.engine.loose.root, &prepared)
        });
        if let Some(ordinal) = fail_at {
            assert_reached(&baseline, &sites, ordinal);
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("injected publication error")
            );
        } else {
            result.unwrap();
            eprintln!("content stage boundaries ({}): {sites:?}", sites.len());
            assert!(sites.contains(&"packed.content-generation.shard-pack-sync"));
            assert!(sites.contains(&"packed.content-generation.shard-manifest-sync"));
            assert!(sites.contains(&"packed.content-generation.index-sync"));
            baseline = sites;
        }
        // No stage is authorized until the catalog head names it. Reopen drops
        // both an incomplete stage and a complete-but-unpublished one.
        drop(content);
        drop(store);
        let reopened = PackedObjectStore::open(&storage).unwrap();
        let generations = storage.join("content-generations");
        assert!(
            directory_names(&generations).is_empty(),
            "stage generation {installed} at {fail_at:?}"
        );
        assert_eq!(reopened.content_store().get(id).unwrap(), CONTENT);
        let generation_parent_sync = "packed.content-generation.enclosing-root-sync";
        let (authority, retry) = capture(None, || {
            stage_content_generation(&reopened.engine.loose.root, &prepared)
        });
        assert_eq!(authority.unwrap().generation, installed);
        assert!(
            retry.contains(&generation_parent_sync),
            "visible generation root skipped retry sync: {retry:?}"
        );
        let root_at = retry
            .iter()
            .position(|site| *site == generation_parent_sync)
            .unwrap();
        let terminal = retry
            .iter()
            .rposition(|site| *site == "durability.device-flush")
            .unwrap();
        assert!(
            root_at < terminal,
            "generation became selectable before terminal flush: {retry:?}"
        );
    }
}

fn empty_generation_index(parent: &Path, generation: u64) -> PathBuf {
    let index = ContentGenerationManifest::new(generation, Vec::new())
        .unwrap()
        .index()
        .unwrap()
        .encoded()
        .unwrap();
    let digest = *blake3::hash(&index).as_bytes();
    let path = content_generation_index_path(parent, generation, &digest);
    fs::write(&path, index).unwrap();
    path
}

#[test]
fn generation_cleanup_returned_error_matrix() {
    // Keep a genuine selected index, stale authenticated index, an incomplete
    // stage, and a foreign numeric entry. Only the latter must be left untouched
    // alongside the selected index and its directory.
    let run = |fail_at| {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("content-generations");
        let selected = parent.join("1");
        let stale = parent.join("2");
        let partial = parent.join("3");
        let foreign = parent.join("4");
        for child in [&selected, &stale, &partial, &foreign] {
            fs::create_dir_all(child).unwrap();
        }
        let selected_index = empty_generation_index(&parent, 1);
        let selected_bytes = fs::read(&selected_index).unwrap();
        let stale_index = empty_generation_index(&parent, 2);
        let partial_index = parent.join(format!("3-{}.manifest", "0".repeat(64)));
        fs::write(&partial_index, b"torn last write").unwrap();
        fs::write(partial.join("shard-000000.pack"), b"partial payload").unwrap();
        fs::write(foreign.join("unknown"), b"do not delete").unwrap();
        let held = PrivateDirectory::open(root.path(), false).unwrap();
        let cleanup = || {
            let directory = generation_parent(&held)?.unwrap();
            let name = stale_index.file_name().unwrap();
            let (_, digest) = parse_index_file_name(name.to_str().unwrap()).unwrap();
            remove_indexed_generation(&directory, name, 2, digest, &mut || Ok(()))?;
            remove_partial_generations(
                &held,
                Some(1),
                &mut (),
                |_| Ok(()),
                |_| crate::publication_fault::before("packed.content-generation.test-device-flush"),
            )
        };
        let (result, sites) = capture(fail_at, cleanup);
        if let Some(ordinal) = fail_at {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("injected publication error"),
                "{ordinal}: {sites:?}"
            );
        } else {
            result.unwrap();
        }
        assert_eq!(fs::read(&selected_index).unwrap(), selected_bytes);
        assert!(selected.is_dir());
        assert_eq!(fs::read(foreign.join("unknown")).unwrap(), b"do not delete");
        assert!(!stale.exists() || stale_index.is_file());
        for _ in 0..2 {
            cleanup().unwrap();
            assert_eq!(fs::read(&selected_index).unwrap(), selected_bytes);
            assert!(selected.is_dir());
            assert_eq!(fs::read(foreign.join("unknown")).unwrap(), b"do not delete");
            assert!(!stale.exists());
            assert!(!stale_index.exists());
            assert!(!partial.exists());
            assert!(!partial_index.exists());
        }
        sites
    };
    let baseline = run(None);
    eprintln!(
        "content cleanup boundaries ({}): {baseline:?}",
        baseline.len()
    );
    assert!(baseline.contains(&"packed.content-generation.test-device-flush"));
    for ordinal in 0..baseline.len() {
        assert_reached(&baseline, &run(Some(ordinal)), ordinal);
    }
}

#[tokio::test]
async fn checked_generation_still_reclaims_complete_unpublished_stage() {
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("store");
    let store = PackedObjectStore::create(&storage).unwrap();
    let heads = LocalPublicationStore::new(root.path().join("repository.head"));
    let content = store.content_store();
    let id = content.put(CONTENT).unwrap();
    RepositoryPublisher::new(&store, &content, &heads)
        .initialize(&Repository::new(Tree::new()))
        .await
        .unwrap();
    let plan = store
        .plan_repack(&heads, RepackOptions::default())
        .await
        .unwrap();
    store.execute_repack(&heads, plan).unwrap();
    let generation = store.catalog().unwrap().content_generation();
    let parent = storage.join("content-generations");
    let active = parent.join(generation.generation.to_string());
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
    for name in directory_names(&active) {
        File::options()
            .write(true)
            .open(active.join(name))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let selected = SelectedContentGeneration::open(&store.engine.loose.root, generation)
        .unwrap()
        .unwrap();
    let files = selected
        .stamps()
        .unwrap()
        .expect("explicitly aged the selected shard files");
    assert!(!files.is_empty());
    record_content_generation_check(
        &selected.parent,
        &ContentGenerationCheck { generation, files },
    )
    .unwrap();

    let orphan_number = generation.generation + 1;
    let orphan = parent.join(orphan_number.to_string());
    fs::create_dir(&orphan).unwrap();
    let orphan_index = empty_generation_index(&parent, orphan_number);
    drop(content);
    drop(store);
    for _ in 0..2 {
        let reopened = PackedObjectStore::open(&storage).unwrap();
        assert_eq!(reopened.catalog().unwrap().content_generation(), generation);
        assert_eq!(reopened.content_store().get(id).unwrap(), CONTENT);
        assert!(!orphan_index.exists());
        assert!(!orphan.exists());
    }
}

#[test]
fn retired_generation_cleanup_does_not_cross_failed_authority_barrier() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("content-generations");
    let old = parent.join("1");
    fs::create_dir_all(&old).unwrap();
    let index = empty_generation_index(&parent, 1);
    let held = generation_parent(&PrivateDirectory::open(root.path(), false).unwrap())
        .unwrap()
        .unwrap();
    let name = index.file_name().unwrap();
    let (_, digest) = parse_index_file_name(name.to_str().unwrap()).unwrap();
    let evidence = fs::read(&index).unwrap();
    let fail = &mut || Err(io::Error::other("authority not durable").into());
    assert!(remove_indexed_generation(&held, name, 1, digest, fail).is_err());
    assert!(old.is_dir());
    assert_eq!(fs::read(&index).unwrap(), evidence);
}

#[tokio::test]
async fn packed_loose_backend_does_not_reopen_replaced_logical_root() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("store");
    let displaced = root.path().join("displaced");
    let store = PackedObjectStore::create_with_loose_threshold(&path, 0).unwrap();
    let content = store.content_store();
    let old_content = content.put(CONTENT).unwrap();
    let (old_object, bytes) = object("old loose object");
    store.put_if_absent(old_object, &bytes).await.unwrap();
    fs::rename(&path, &displaced).unwrap();
    // Build the coherent replacement without claiming the still-enrolled
    // original SQLite pathname, then move it into that pathname for the test.
    let other = root.path().join("replacement");
    let replacement = PackedObjectStore::create_with_loose_threshold(&other, 0).unwrap();
    let unrelated = replacement
        .content_store()
        .put(b"unrelated new store")
        .unwrap();
    let (unrelated_object, bytes) = object("unrelated new object");
    replacement
        .put_if_absent(unrelated_object, &bytes)
        .await
        .unwrap();
    replacement.close().unwrap();
    fs::rename(&other, &path).unwrap();
    let isolated =
        LooseDirectories::from_held_root(&path, PrivateDirectory::open(&path, false).unwrap());
    let original_replacement =
        fs::read(isolated.path(LooseKind::Content, unrelated.as_bytes())).unwrap();

    assert_eq!(content.get(old_content).unwrap(), CONTENT);
    assert_eq!(store.get(old_object).await.unwrap().id, old_object);
    assert!(!content.observed_contains(unrelated));
    assert!(store.get(unrelated_object).await.is_err());
    assert_eq!(store.engine.loose.content_ids().unwrap(), [old_content]);
    let new_content = VerifiedContent::new(b"write to held original".as_slice()).id();
    let (new_object, bytes) = object("write to held original");
    if cfg!(target_os = "macos") {
        // The strict SQLite pathname handoff cannot open new WAL sidecars
        // after its enrolled parent moved. Refuse authority rather than
        // borrowing the replacement root or falling back to stock syncs.
        let write = content.put(b"write to held original");
        if write.is_ok() {
            assert_eq!(content.get(new_content).unwrap(), b"write to held original");
        }
        assert!(PackedObjectStore::open_with_loose_threshold(&path, 0).is_err());
    } else {
        assert_eq!(content.put(b"write to held original").unwrap(), new_content);
        store.put_if_absent(new_object, &bytes).await.unwrap();
        assert_eq!(store.get(new_object).await.unwrap().id, new_object);
        assert_eq!(content.get(new_content).unwrap(), b"write to held original");
    }
    assert!(
        !isolated
            .path(LooseKind::Content, new_content.as_bytes())
            .exists()
    );
    assert!(
        !isolated
            .path(LooseKind::Object, new_object.as_bytes())
            .exists()
    );
    assert_eq!(
        fs::read(isolated.path(LooseKind::Content, unrelated.as_bytes())).unwrap(),
        original_replacement
    );
}

#[test]
fn failed_loose_install_reestablishes_shard_barrier_before_settlement() {
    let root = tempfile::tempdir().unwrap();
    let storage = root.path().join("store");
    let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
    let content = VerifiedContent::new(CONTENT);
    let id = content.id();
    let attempt = |store: &PackedObjectStore| {
        store.engine.writing_loose(
            LooseKind::Content,
            &[*id.as_bytes()],
            |error| content_catalog_error(id, error),
            || store.engine.content.put_whole(content),
        )
    };
    let (result, sites) = capture(None, || attempt(&store));
    result.unwrap();
    let install = sites
        .iter()
        .position(|site| *site == "directory.rename-install")
        .unwrap();
    #[cfg(target_os = "macos")]
    let directory_sync = "durability.fsync";
    #[cfg(not(target_os = "macos"))]
    let directory_sync = "durability.directory-sync";
    let shard_sync = sites
        .iter()
        .enumerate()
        .skip(install + 1)
        .find(|(_, site)| **site == directory_sync)
        .unwrap()
        .0;
    let interrupted_root = tempfile::tempdir().unwrap();
    let interrupted_storage = interrupted_root.path().join("store");
    let interrupted =
        PackedObjectStore::create_with_loose_threshold(&interrupted_storage, 0).unwrap();
    let (failure, reached) = capture(Some(shard_sync), || attempt(&interrupted));
    assert_reached(&sites, &reached, shard_sync);
    assert!(format!("{:?}", failure.unwrap_err()).contains("injected publication error"));
    assert!(
        reached[shard_sync + 1..].contains(&directory_sync),
        "forgot loose intent without retrying failed shard sync: {reached:?}"
    );
    assert!(
        interrupted
            .catalog()
            .unwrap()
            .pending_loose()
            .unwrap()
            .is_empty()
    );
    drop(interrupted);
    let reopened = PackedObjectStore::open(&interrupted_storage).unwrap();
    assert_eq!(reopened.content_store().get(id).unwrap(), CONTENT);
    assert!(reopened.stored_bytes().unwrap().loose_content > 0);
}

#[cfg(target_os = "macos")]
#[test]
fn packed_loose_failed_returned_error_recovery_refuses_retry_and_close() {
    const WRITE_ERROR: &str = "test write returned error after install";
    const RECOVERY_FLUSH: &str = "durability.device-flush";
    let root = tempfile::tempdir().unwrap();
    let value = VerifiedContent::new(b"present before failed loose recovery".as_slice());
    let id = value.id();
    let key = *id.as_bytes();
    let attempt = |store: &PackedObjectStore| {
        store.engine.writing_loose(
            LooseKind::Content,
            &[key],
            |error| content_catalog_error(id, error),
            || {
                store.engine.content.put_whole(value)?;
                // Model the payload writer returning an error after making the
                // file visible; finish_loose_write now runs ordinary recovery.
                Err(ContentStoreError::Io(io::Error::other(WRITE_ERROR)))
            },
        )
    };
    let probe =
        PackedObjectStore::create_with_loose_threshold(root.path().join("probe"), 0).unwrap();
    let (result, baseline) = capture(None, || attempt(&probe));
    assert!(matches!(result, Err(ContentStoreError::Io(error))
        if error.to_string() == WRITE_ERROR));
    assert_loose_content_settled(&probe, value);
    probe.close().unwrap();
    let cut = baseline
        .iter()
        .rposition(|site| *site == RECOVERY_FLUSH)
        .unwrap();

    let storage = root.path().join("store");
    let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
    let (result, observed) = capture(Some(cut), || attempt(&store));
    assert_reached(&baseline, &observed, cut);
    assert!(matches!(result, Err(ContentStoreError::Io(error))
        if error.to_string() == WRITE_ERROR));
    let path = store.engine.loose.path(LooseKind::Content, &key);
    assert!(path.is_file(), "the write must have installed the file");
    assert_loose_retry_refused(&store, value);
    assert!(matches!(store.close(), Err(ObjectStoreError::Integrity(_))));

    let reopened = PackedObjectStore::open_with_loose_threshold(&storage, 0).unwrap();
    assert_loose_content_settled(&reopened, value);
    let items = [ContentItem::new(value, None)];
    assert_eq!(
        block_on(reopened.put_publication(&[], &items)).unwrap(),
        StoredWrite::default()
    );
    assert_loose_content_settled(&reopened, value);
    reopened.close().unwrap();
}

#[test]
fn retired_sweep_tree_cleanup_retries_every_unlink() {
    let run = |fail_at| {
        let root = tempfile::tempdir().unwrap();
        let retired = root.path().join(sweep::RETIRED_DIRECTORY);
        let shard = retired.join("sweep-debris").join("01");
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join("payload"), b"old pinned data").unwrap();
        let live = root.path().join("live");
        fs::write(&live, b"keep").unwrap();
        let held = PrivateDirectory::open(root.path(), false).unwrap();
        let (result, sites) = capture(fail_at, || sweep::remove_retired(&held));
        if fail_at.is_some() {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("injected publication error")
            );
            assert!(retired.exists());
        } else {
            result.unwrap();
        }
        for _ in 0..2 {
            sweep::remove_retired(&held).unwrap();
            assert!(!retired.exists());
            assert_eq!(fs::read(&live).unwrap(), b"keep");
        }
        sites
    };
    let baseline = run(None);
    eprintln!(
        "retired sweep tree boundaries ({}): {baseline:?}",
        baseline.len()
    );
    assert!(baseline.contains(&"directory.retired-leaf-unlink"));
    for ordinal in 0..baseline.len() {
        assert_reached(&baseline, &run(Some(ordinal)), ordinal);
    }
}

#[tokio::test]
async fn repacked_loose_content_returned_error_matrix() {
    let mut baseline = Vec::new();
    for ordinal in 0_usize.. {
        let fail_at = ordinal.checked_sub(1);
        if fail_at == Some(baseline.len()) {
            break;
        }
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("store");
        let store = PackedObjectStore::create_with_loose_threshold(&storage, 0).unwrap();
        let heads = LocalPublicationStore::new(root.path().join("repository.head"));
        let content = store.content_store();
        let id = content.put(CONTENT).unwrap();
        RepositoryPublisher::new(&store, &content, &heads)
            .initialize(&Repository::new(Tree::new()))
            .await
            .unwrap();
        let plan = store
            .plan_repack(&heads, RepackOptions::default())
            .await
            .unwrap();
        store.execute_repack(&heads, plan).unwrap();
        let selected = store.catalog().unwrap().content_generation();
        let loose_path = store.engine.loose.path(LooseKind::Content, id.as_bytes());
        assert!(!loose_path.exists());
        // Recreate the genuine, redundant loose fallback of an interrupted repack.
        store
            .engine
            .writing_loose(
                LooseKind::Content,
                &[*id.as_bytes()],
                |error| content_catalog_error(id, error),
                || {
                    store
                        .engine
                        .content
                        .put_whole(VerifiedContent::new(CONTENT))
                },
            )
            .unwrap();
        let mut catalog = store.catalog().unwrap();
        let manifest = SelectedContentGeneration::open(&store.engine.loose.root, selected)
            .unwrap()
            .unwrap()
            .validate()
            .unwrap();
        let (result, sites) = capture(fail_at, || {
            retire_repacked_content(&mut catalog, &store.engine.loose, selected, Some(&manifest))
        });
        if let Some(ordinal) = fail_at {
            assert_reached(&baseline, &sites, ordinal);
            assert_storage_cut(&result.unwrap_err(), sites[ordinal]);
        } else {
            result.unwrap();
            assert!(sites.contains(&"directory.leaf-unlink"));
            assert!(
                sites
                    .iter()
                    .any(|site| matches!(*site, "durability.directory-sync" | "durability.fsync"))
            );
            eprintln!(
                "repacked loose retirement boundaries ({}): {sites:?}",
                sites.len()
            );
            baseline = sites;
        }
        assert_eq!(catalog.content_generation(), selected);
        drop(catalog);
        drop(content);
        drop(store);
        for _ in 0..2 {
            let reopened = PackedObjectStore::open(&storage).unwrap();
            assert_eq!(reopened.catalog().unwrap().content_generation(), selected);
            assert_eq!(reopened.content_store().get(id).unwrap(), CONTENT);
            let retained = fs::symlink_metadata(&loose_path)
                .ok()
                .map(|meta| meta.len());
            // If the authoritative intent itself failed, reopen may retain the
            // redundant fallback. It must not infer a deletion from absence of
            // that intent. A later explicit retirement reestablishes authority.
            let intent_failed = fail_at.is_some_and(|cut| {
                cut < baseline
                    .iter()
                    .position(|site| *site == "packed.loose-intent.after-commit")
                    .unwrap()
            });
            if retained.is_some() {
                assert!(
                    intent_failed,
                    "loose retirement left a fallback after its durable intent"
                );
                assert_eq!(
                    reopened.stored_bytes().unwrap().loose_content,
                    retained.unwrap()
                );
                let mut catalog = reopened.catalog().unwrap();
                let manifest =
                    SelectedContentGeneration::open(&reopened.engine.loose.root, selected)
                        .unwrap()
                        .unwrap()
                        .validate()
                        .unwrap();
                retire_repacked_content(
                    &mut catalog,
                    &reopened.engine.loose,
                    selected,
                    Some(&manifest),
                )
                .unwrap();
            }
            assert!(!loose_path.exists());
            assert_eq!(reopened.stored_bytes().unwrap().loose_content, 0);
            assert!(
                reopened
                    .catalog()
                    .unwrap()
                    .pending_loose()
                    .unwrap()
                    .is_empty()
            );
        }
    }
}
