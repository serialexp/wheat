//! Ordinary Darwin durable opens have no authority to bootstrap a locator.

use std::os::unix::fs::{MetadataExt, symlink};

use futures::executor::block_on;
use wheat_core::{DirectoryEntry, DirectoryNode, Repository, Tree, TreeId};

use super::*;
use crate::packed::{
    catalog::{CATALOG_BEFORE_AUTHORITY, CATALOG_LOCK_FILE, LOCATOR_FILE},
    files::{CONTENT_GENERATION_CHECK_FILE, CONTENT_GENERATION_CHECK_PARTIAL},
};
use crate::{RepositoryPublisher, publication_fault::capture};

const GENERATIONS: &str = "content-generations";
const SIBLINGS: [&str; 4] = [
    "loose-objects",
    "loose-content",
    GENERATIONS,
    RETIRED_DIRECTORY,
];
const SIDECARS: [&str; 3] = [
    "catalog-locator.sqlite3-journal",
    "catalog-locator.sqlite3-wal",
    "catalog-locator.sqlite3-shm",
];
const CONTENT: &[u8] = b"authoritative content that must survive a lost packed sibling";

#[derive(Clone, Copy, Debug)]
enum Entry {
    Default,
    Traced,
    LooseThreshold,
}

impl Entry {
    const ALL: [Self; 3] = [Self::Default, Self::Traced, Self::LooseThreshold];

    fn open(self, root: &Path) -> Result<PackedObjectStore, ObjectStoreError> {
        match self {
            Self::Default => PackedObjectStore::open(root),
            Self::Traced => PackedObjectStore::open_traced(root).map(|(store, _)| store),
            Self::LooseThreshold => PackedObjectStore::open_with_loose_threshold(root, 0),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum PackedLoss {
    Missing,
    Empty,
    LockOnly,
}

impl PackedLoss {
    const ALL: [Self; 3] = [Self::Missing, Self::Empty, Self::LockOnly];

    fn install(self, root: &Path) {
        let packed = root.join("packed");
        match self {
            Self::Missing => assert!(!packed.exists()),
            Self::Empty => fs::create_dir(packed).unwrap(),
            Self::LockOnly => {
                fs::create_dir(&packed).unwrap();
                File::create(packed.join(CATALOG_LOCK_FILE)).unwrap();
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Payload {
    Directory,
    File(Vec<u8>),
    Symlink(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
struct ObservedEntry {
    device: u64,
    inode: u64,
    mode: u32,
    modified: (i64, i64),
    payload: Payload,
}

// Capture the entire small fixture, including outside symlink targets and any
// displaced packed authority. Never follow a link when taking the snapshot.
fn snapshot(scratch: &Path) -> BTreeMap<PathBuf, ObservedEntry> {
    fn walk(root: &Path, path: &Path, entries: &mut BTreeMap<PathBuf, ObservedEntry>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        let payload = if metadata.is_dir() {
            for child in fs::read_dir(path).unwrap() {
                walk(root, &child.unwrap().path(), entries);
            }
            Payload::Directory
        } else if metadata.is_symlink() {
            Payload::Symlink(fs::read_link(path).unwrap())
        } else {
            assert!(metadata.is_file(), "unexpected fixture entry: {path:?}");
            Payload::File(fs::read(path).unwrap())
        };
        entries.insert(
            path.strip_prefix(root).unwrap().to_owned(),
            ObservedEntry {
                device: metadata.dev(),
                inode: metadata.ino(),
                mode: metadata.mode(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
                payload,
            },
        );
    }
    let mut entries = BTreeMap::new();
    walk(scratch, scratch, &mut entries);
    entries
}

fn observe_open<T>(run: impl FnOnce() -> T) -> (T, bool, Vec<&'static str>) {
    // Armed immediately before the public entry. The catalog runs this one-shot
    // hook just before any physical head or active authority recovery. Taking a
    // still-armed hook after refusal proves the open never crossed that boundary.
    CATALOG_BEFORE_AUTHORITY.with(|hook| {
        assert!(hook.replace(Some(Box::new(|| {}))).is_none());
    });
    let (outcome, sites) = capture(None, run);
    let reached_authority = CATALOG_BEFORE_AUTHORITY.with(|hook| hook.take().is_none());
    (outcome, reached_authority, sites)
}

fn check_refusal(
    failures: &mut Vec<String>,
    label: impl fmt::Debug,
    entry: Entry,
    scratch: &Path,
    root: &Path,
) {
    let before = snapshot(scratch);
    // Drop even an erroneously opened store inside capture, so the comparison
    // also detects mutations and syncs from close/unwinding on the bad path.
    let (outcome, reached_authority, sites) = observe_open(|| entry.open(root).map(drop));
    let after = snapshot(scratch);
    let changed = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect::<std::collections::BTreeSet<_>>();
    // No injected failure: a missing-authority rejection must not just happen
    // to fail later in SQLite or cleanup, after creating the very ledger at issue.
    if outcome.is_ok() || reached_authority || !sites.is_empty() || !changed.is_empty() {
        failures.push(format!(
            "{entry:?} / {label:?}: outcome={outcome:?}, reached physical recovery={reached_authority}, publication sites={sites:?}, changed paths={changed:?}"
        ));
    }
}

fn assert_matrix(failures: Vec<String>) {
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn check_packed_losses(
    failures: &mut Vec<String>,
    evidence: impl fmt::Debug,
    setup: impl Fn(&Path, &Path),
) {
    for entry in Entry::ALL {
        for loss in PackedLoss::ALL {
            let scratch = tempfile::tempdir().unwrap();
            let root = scratch.path().join("store");
            fs::create_dir(&root).unwrap();
            setup(scratch.path(), &root);
            loss.install(&root);
            check_refusal(failures, (&evidence, loss), entry, scratch.path(), &root);
        }
    }
}

#[test]
fn existing_only_refuses_missing_root_and_pristine_packed_losses() {
    let mut failures = Vec::new();
    for entry in Entry::ALL {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("missing-ancestor/store");
        check_refusal(&mut failures, "missing root", entry, scratch.path(), &root);
    }
    check_packed_losses(&mut failures, "no sibling evidence", |_, _| {});
    assert_matrix(failures);
}

#[test]
fn shallow_sibling_evidence_refuses_packed_losses_before_recovery() {
    let mut failures = Vec::new();
    for name in SIBLINGS {
        check_packed_losses(&mut failures, (name, "empty directory"), |_, root| {
            fs::create_dir(root.join(name)).unwrap();
        });
        check_packed_losses(&mut failures, (name, "regular file"), |_, root| {
            fs::write(root.join(name), b"wrong type; preserve this entry").unwrap();
        });
        check_packed_losses(
            &mut failures,
            (name, "directory symlink"),
            |scratch, root| {
                let outside = scratch.join("outside");
                fs::create_dir(&outside).unwrap();
                fs::write(outside.join("keep"), b"outside store").unwrap();
                symlink(outside, root.join(name)).unwrap();
            },
        );
        check_packed_losses(
            &mut failures,
            (name, "dangling symlink"),
            |scratch, root| {
                symlink(scratch.join("absent"), root.join(name)).unwrap();
            },
        );
    }
    assert_matrix(failures);
}

#[test]
fn genuine_loose_and_retired_payloads_refuse_packed_losses() {
    let mut failures = Vec::new();
    check_packed_losses(&mut failures, "loose metadata record", |_, root| {
        let bytes = DirectoryNode::new([(
            "child".into(),
            DirectoryEntry::Directory(TreeId::of_canonical_bytes(b"child tree")),
        )])
        .unwrap()
        .canonical_bytes();
        let id = ObjectId::of_canonical_bytes(&bytes);
        let objects = LooseObjectStore::new(root.join("loose-objects"));
        block_on(objects.put_if_absent(id, &bytes)).unwrap();
        assert!(block_on(objects.get(id)).is_ok());
    });
    check_packed_losses(&mut failures, "loose content record", |_, root| {
        let content = ContentStore::new(root.join("loose-content"));
        let id = content.put(CONTENT).unwrap();
        assert_eq!(content.get(id).unwrap(), CONTENT);
    });
    check_packed_losses(&mut failures, "retired sweep payload", |_, root| {
        add_retired_payload(root);
    });
    assert_matrix(failures);
}

fn add_retired_payload(root: &Path) {
    let shard = root
        .join(RETIRED_DIRECTORY)
        .join("sweep-interrupted")
        .join("01");
    fs::create_dir_all(&shard).unwrap();
    fs::write(shard.join("payload"), b"previously pinned payload").unwrap();
}

fn add_partial_generation(root: &Path, generation: u64) {
    let parent = root.join(GENERATIONS);
    let child = parent.join(generation.to_string());
    fs::create_dir_all(&child).unwrap();
    fs::write(child.join("shard-000000.pack"), b"unfinished pack").unwrap();
    fs::write(
        content_generation_index_path(&parent, generation, &[0; 32]),
        b"interrupted index",
    )
    .unwrap();
}

#[test]
fn generation_index_check_and_partial_evidence_refuse_packed_losses() {
    let mut failures = Vec::new();
    check_packed_losses(
        &mut failures,
        "authenticated index and numeric directory",
        |_, root| {
            let parent = root.join(GENERATIONS);
            fs::create_dir_all(parent.join("1")).unwrap();
            let index = ContentGenerationManifest::new(1, Vec::new())
                .unwrap()
                .index()
                .unwrap()
                .encoded()
                .unwrap();
            let digest = blake3::hash(&index);
            fs::write(
                content_generation_index_path(&parent, 1, digest.as_bytes()),
                index,
            )
            .unwrap();
        },
    );
    check_packed_losses(
        &mut failures,
        "partial generation and invalid index",
        |_, root| {
            add_partial_generation(root, 1);
        },
    );
    for (leaf, bytes) in [
        (
            CONTENT_GENERATION_CHECK_FILE,
            wheat_core::encode_content_generation_check(&ContentGenerationCheck {
                generation: PhysicalContentGeneration {
                    generation: 1,
                    manifest: [7; 32],
                },
                files: Vec::new(),
            })
            .unwrap(),
        ),
        (
            CONTENT_GENERATION_CHECK_PARTIAL,
            b"interrupted check write".to_vec(),
        ),
    ] {
        check_packed_losses(&mut failures, leaf, |_, root| {
            let parent = root.join(GENERATIONS);
            fs::create_dir(&parent).unwrap();
            fs::write(parent.join(leaf), &bytes).unwrap();
        });
    }
    assert_matrix(failures);
}

#[test]
fn zero_byte_version_zero_and_orphan_sidecars_never_authorize_bootstrap() {
    let mut failures = Vec::new();
    for entry in Entry::ALL {
        for evidence in ["zero-byte main", "version-zero main"]
            .into_iter()
            .chain(SIDECARS)
        {
            for established in [false, true] {
                let scratch = tempfile::tempdir().unwrap();
                let root = scratch.path().join("store");
                let packed = root.join("packed");
                fs::create_dir_all(&packed).unwrap();
                if established {
                    add_partial_generation(&root, 1);
                    add_retired_payload(&root);
                }
                match evidence {
                    "zero-byte main" => {
                        File::create(packed.join(LOCATOR_FILE)).unwrap();
                    }
                    "version-zero main" => {
                        // VACUUM gives a nonempty SQLite header and zero objects,
                        // rather than a second test of the zero-length inode.
                        let db = rusqlite::Connection::open(packed.join(LOCATOR_FILE)).unwrap();
                        db.execute_batch("VACUUM").unwrap();
                        let version: i64 = db
                            .pragma_query_value(None, "user_version", |row| row.get(0))
                            .unwrap();
                        let objects: i64 = db
                            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
                            .unwrap();
                        assert_eq!((version, objects), (0, 0));
                        db.close().unwrap();
                        assert!(fs::metadata(packed.join(LOCATOR_FILE)).unwrap().len() > 0);
                    }
                    sidecar => fs::write(packed.join(sidecar), b"orphaned SQLite sidecar").unwrap(),
                }
                check_refusal(
                    &mut failures,
                    (evidence, established),
                    entry,
                    scratch.path(),
                    &root,
                );
            }
        }
    }
    assert_matrix(failures);
}

// Create a real selected generation, not merely a payload whose name looks
// plausible. Start from a genuinely owned store root.
fn create_selected_fixture(scratch: &Path, root: &Path) -> (PhysicalContentGeneration, ContentId) {
    let store = PackedObjectStore::create(root).unwrap();
    let content = store.content_store();
    let id = content.put(CONTENT).unwrap();
    let heads = LocalPublicationStore::new(scratch.join("repository.head"));
    block_on(
        RepositoryPublisher::new(&store, &content, &heads)
            .initialize(&Repository::new(Tree::new())),
    )
    .unwrap();
    let plan = block_on(store.plan_repack(&heads, RepackOptions::default())).unwrap();
    store.execute_repack(&heads, plan).unwrap();
    let generation = store.catalog().unwrap().content_generation();
    assert_ne!(generation, super::super::catalog::no_content_generation());
    assert!(!content.path(id).exists());
    assert_eq!(content.get(id).unwrap(), CONTENT);
    drop(content);
    store.close().unwrap();
    assert!(root.join("packed").join(LOCATOR_FILE).is_file());
    (generation, id)
}

#[test]
fn selected_generation_with_lost_packed_sibling_is_not_an_empty_store() {
    let mut failures = Vec::new();
    check_packed_losses(
        &mut failures,
        "genuine selected generation",
        |scratch, root| {
            fs::remove_dir(root).unwrap(); // only the empty matrix scaffolding
            create_selected_fixture(scratch, root);
            fs::rename(root.join("packed"), scratch.join("displaced-packed")).unwrap();
            // A loose sibling would mask the missing generation check on exact V4.
            for name in ["loose-objects", "loose-content"] {
                assert!(!root.join(name).exists());
            }
        },
    );
    assert_matrix(failures);
}

#[test]
fn valid_locator_admits_recovery_without_losing_selected_generation() {
    for entry in Entry::ALL {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("store");
        let (selected, id) = create_selected_fixture(scratch.path(), &root);
        let orphan = selected.generation + 1;
        add_partial_generation(&root, orphan);
        add_retired_payload(&root);
        let (result, reached_authority, sites) = observe_open(|| entry.open(&root));
        assert!(reached_authority, "{entry:?}: {result:?}; sites={sites:?}");
        let store = result.unwrap();
        assert_eq!(store.catalog().unwrap().content_generation(), selected);
        assert_eq!(store.content_store().get(id).unwrap(), CONTENT);
        let generations = root.join(GENERATIONS);
        assert!(!generations.join(orphan.to_string()).exists());
        assert!(!content_generation_index_path(&generations, orphan, &[0; 32]).exists());
        assert!(!root.join(RETIRED_DIRECTORY).exists());
        store.close().unwrap();
    }
}
#[test]
fn exclusive_creation_round_trips_and_never_reuses_a_store_root() {
    for entry in Entry::ALL {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("storage");
        let create = || match entry {
            Entry::Default => PackedObjectStore::create(&root),
            Entry::Traced => PackedObjectStore::create_traced(&root).map(|(store, _)| store),
            Entry::LooseThreshold => PackedObjectStore::create_with_loose_threshold(&root, 0),
        };
        let store = create().unwrap();
        let id = store.content_store().put(CONTENT).unwrap();
        store.close().unwrap();
        let before = snapshot(scratch.path());
        assert!(
            matches!(create(), Err(ObjectStoreError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(snapshot(scratch.path()), before);
        let reopened = entry.open(&root).unwrap();
        assert_eq!(reopened.content_store().get(id).unwrap(), CONTENT);
        reopened.close().unwrap();
    }
}
