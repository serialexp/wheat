//! Exercise returned syscall errors, then reopen and retry the same maintenance.

use std::path::Path;

use futures::executor::block_on;
use wheat_core::{DirectoryEntry, DirectoryNode, Repository, RepositoryEnvelopeId, Tree, TreeId};

use super::*;
use crate::{
    CollectableStructure, PinnedObjects, PoolHeads, RepositoryPublisher, SnapshotLimits,
    collect_structure, publication_fault::capture, validate_heads,
};

const CONTENT: &[u8] = b"sweep must not remove content";

#[test]
fn packed_loose_batch_flushes_once_before_settlement_and_reconciles_on_retry() {
    let dir = tempfile::tempdir().unwrap();
    let store = PackedObjectStore::open_with_loose_threshold(dir.path(), 0).unwrap();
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
        1,
        "{sites:?}"
    );

    let other = tempfile::tempdir().unwrap();
    let store = PackedObjectStore::open_with_loose_threshold(other.path(), 0).unwrap();
    let content = store.content_store();
    let terminal = sites
        .iter()
        .position(|site| *site == "durability.device-flush")
        .unwrap();
    let (result, _) = capture(Some(terminal), || content.put_many(&verified, 1));
    assert!(result.is_err());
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
    let (retry, retry_sites) = capture(None, || content.put_many(&verified, 1));
    retry.unwrap();
    assert_eq!(
        retry_sites
            .iter()
            .filter(|site| **site == "durability.device-flush")
            .count(),
        1,
        "{retry_sites:?}"
    );
    drop(content);
    store.close().unwrap();
    let reopened = PackedObjectStore::open(other.path()).unwrap();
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
        let store = PackedObjectStore::open(&storage).unwrap();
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
            assert!(
                format!("{error:?}").contains("injected publication error"),
                "{ordinal} ({}) returned {error:?}",
                sites[ordinal]
            );
        } else {
            result.unwrap();
            assert!(!sites.is_empty());
            eprintln!("sweep boundaries ({}): {sites:?}", sites.len());
            baseline = sites;
        }

        // Pre-sweep readers retain access even when a late cleanup syscall fails.
        // Diagnose pin failures separately from the on-disk recovery assertions.
        let pinned = PinnedObjects::new(store.clone(), Some(pin));
        for id in [fixture.packed, fixture.loose[0], fixture.loose[1]] {
            if let Err(error) = pinned.get(id).await {
                failed_pins.push((fail_at, fail_at.map(|i| baseline[i]), error));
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
        let store = PackedObjectStore::open(root.path()).unwrap();
        let written = [1; 32];
        let not_written = [2; 32]; // This shard is absent: its parent must be synced instead.
        let path = store.engine.loose.path(LooseKind::Object, &written);
        let temporary = path.with_file_name(format!(".{}.4242.0.tmp", hex::encode(written)));
        assert_eq!(
            store
                .engine
                .intend_loose_writes(LooseKind::Object, &[written, not_written])
                .unwrap(),
            [written, not_written]
        );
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
        }
        drop(store);
        for _ in 0..2 {
            let reopened = PackedObjectStore::open(root.path()).unwrap();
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
        let store = PackedObjectStore::open_with_loose_threshold(&storage, 0).unwrap();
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
        let authority = stage_content_generation(&reopened.engine.loose.root, &prepared).unwrap();
        assert_eq!(authority.generation, installed);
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
    let store = PackedObjectStore::open(&storage).unwrap();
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
    let store = PackedObjectStore::open_with_loose_threshold(&path, 0).unwrap();
    let content = store.content_store();
    let old_content = content.put(CONTENT).unwrap();
    let (old_object, bytes) = object("old loose object");
    store.put_if_absent(old_object, &bytes).await.unwrap();
    fs::rename(&path, &displaced).unwrap();
    // Place a different, coherent store at exactly the old pathname.
    let replacement = PackedObjectStore::open_with_loose_threshold(&path, 0).unwrap();
    let unrelated = replacement
        .content_store()
        .put(b"unrelated new store")
        .unwrap();
    let (unrelated_object, bytes) = object("unrelated new object");
    replacement
        .put_if_absent(unrelated_object, &bytes)
        .await
        .unwrap();

    assert_eq!(content.get(old_content).unwrap(), CONTENT);
    assert_eq!(store.get(old_object).await.unwrap().id, old_object);
    assert!(!content.contains(unrelated));
    assert!(store.get(unrelated_object).await.is_err());
    assert_eq!(store.engine.loose.content_ids().unwrap(), [old_content]);
    let new_content = content.put(b"write to held original").unwrap();
    let (new_object, bytes) = object("write to held original");
    store.put_if_absent(new_object, &bytes).await.unwrap();
    assert!(!replacement.content_store().contains(new_content));
    assert!(replacement.get(new_object).await.is_err());
    assert_eq!(store.get(new_object).await.unwrap().id, new_object);
    assert_eq!(content.get(new_content).unwrap(), b"write to held original");
}

#[test]
fn failed_loose_install_reestablishes_shard_barrier_before_settlement() {
    let root = tempfile::tempdir().unwrap();
    let store = PackedObjectStore::open_with_loose_threshold(root.path(), 0).unwrap();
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
    let interrupted =
        PackedObjectStore::open_with_loose_threshold(interrupted_root.path(), 0).unwrap();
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
    let reopened = PackedObjectStore::open(interrupted_root.path()).unwrap();
    assert_eq!(reopened.content_store().get(id).unwrap(), CONTENT);
    assert!(reopened.stored_bytes().unwrap().loose_content > 0);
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
        let store = PackedObjectStore::open_with_loose_threshold(&storage, 0).unwrap();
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
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("injected publication error")
            );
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
