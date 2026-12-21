#![cfg(any(target_os = "linux", target_os = "macos"))]

//! A small differential model for clean source-to-target switches. Both views
//! are authored in the object store, so another tool's path handling cannot
//! silently coalesce logical names before Wheat reaches materialization. The
//! simulated lookup key is only for this alphabet; native Wheat must learn
//! equivalence from the actual workspace namespace.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write as _},
    path::Path,
    process::{Command, Output},
};

use wheat_client::{
    local, workspace_metadata::WorkspaceMetadata, workspace_registry::WorkspaceRegistry,
};
use wheat_core::{
    ChangeId, ChangeProposal, EditOperation, EditRecord, EditTransition, FileKind, FileValue,
    RevisionEdits, ViewId,
};
use wheat_store::{
    MerkleTreeStore, PersistedRepositoryMutator, PublicationStore as _, RepositoryReader,
    TreeWalkLimits,
};

const CASE: [&str; 2] = ["Report", "report"];
const CASE_DIRECTORIES: [&str; 2] = ["dir", "DIR"];
const NORMALIZATION: [&str; 2] = ["caf\u{e9}", "cafe\u{301}"];
const PREFLIGHT: &str = "preflight-complete";

type Files = BTreeMap<String, Vec<u8>>;

#[derive(Clone, Copy, Debug)]
struct Equivalence {
    case: bool,
    normalization: bool,
}

impl Equivalence {
    fn key(self, path: &str) -> String {
        let mut key = if self.normalization {
            path.replace("e\u{301}", "\u{e9}")
        } else {
            path.to_owned()
        };
        if self.case {
            key.make_ascii_lowercase();
        }
        key
    }

    fn probe(workspace: &Path) -> Self {
        let aliases = |[left, right]: [&str; 2]| {
            // Probe inside the workspace, not by platform name or by assuming
            // that a case-sensitive volume is also normalization-sensitive.
            let dir = tempfile::tempdir_in(workspace).unwrap();
            fs::write(dir.path().join(left), b"marker").unwrap();
            let aliased = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.path().join(right))
            {
                Ok(_) => false,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    assert_eq!(fs::read(dir.path().join(right)).unwrap(), b"marker");
                    true
                }
                Err(error) => panic!("probe {left:?} versus {right:?}: {error}"),
            };
            let mut entries = fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>();
            entries.sort();
            let mut expected = if aliased {
                vec![left]
            } else {
                vec![left, right]
            };
            expected.sort();
            assert_eq!(entries, expected, "volume must store exact probe spellings");
            aliased
        };
        Self {
            case: aliases(CASE),
            normalization: aliases(NORMALIZATION),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Directory,
    File(Vec<u8>),
}

type Snapshot = BTreeMap<String, Entry>;

fn tree(files: &Files) -> Snapshot {
    let mut entries = Snapshot::new();
    for (path, bytes) in files {
        for (index, _) in path.match_indices('/') {
            let old = entries.insert(path[..index].to_owned(), Entry::Directory);
            assert!(matches!(old, None | Some(Entry::Directory)), "{path:?}");
        }
        assert_eq!(
            entries.insert(path.clone(), Entry::File(bytes.clone())),
            None
        );
    }
    entries
}

#[derive(Debug)]
enum Refusal {
    TargetCollision(String, String),
    LiveDirectory(String),
    LiveUntrackedFile(String, String),
    ChangedSpellingAndContent(String, String),
}

impl Refusal {
    fn diagnostic(&self) -> (&str, Option<&str>, &str) {
        match self {
            Self::TargetCollision(other, path) => ("workspace name collision", Some(other), path),
            // An untracked live directory need not be named in the diagnostic.
            Self::LiveDirectory(path) => ("workspace directory spelling", None, path),
            Self::LiveUntrackedFile(other, path) => ("aliases untracked entry", Some(other), path),
            Self::ChangedSpellingAndContent(other, path) => {
                ("cannot atomically respell", Some(other), path)
            }
        }
    }
}

#[derive(Debug)]
struct Scenario {
    source: Files,
    target: Files,
    untracked: Files,
}

impl Scenario {
    fn live(&self) -> Snapshot {
        let mut files = self.source.clone();
        for (path, bytes) in &self.untracked {
            assert_eq!(files.insert(path.clone(), bytes.clone()), None);
        }
        tree(&files)
    }

    fn model(&self, eq: Equivalence) -> Result<Snapshot, Refusal> {
        let desired = tree(&self.target);
        let mut target_slots = BTreeMap::new();
        for path in desired.keys() {
            if let Some(other) = target_slots.insert(eq.key(path), path) {
                return Err(Refusal::TargetCollision(other.clone(), path.clone()));
            }
        }

        let live = self.live();
        let mut live_slots = BTreeMap::new();
        for (path, entry) in &live {
            assert_eq!(live_slots.insert(eq.key(path), (path, entry)), None);
        }
        for (key, wanted) in target_slots {
            let Some(&(stored, entry)) = live_slots.get(&key) else {
                continue;
            };
            if stored == wanted {
                continue;
            }
            // This generator does not request automatic unchanged-leaf renames
            // (which depend on the native rename primitive), manual adoptions,
            // or exact-path overwrites of untracked entries.
            if matches!(entry, Entry::Directory) || desired[wanted] == Entry::Directory {
                return Err(Refusal::LiveDirectory(wanted.clone()));
            }
            if let Some(old) = self.source.get(stored) {
                assert_ne!(old, &self.target[wanted], "unsupported generator case");
                return Err(Refusal::ChangedSpellingAndContent(
                    stored.clone(),
                    wanted.clone(),
                ));
            }
            return Err(Refusal::LiveUntrackedFile(stored.clone(), wanted.clone()));
        }

        let mut files = self.target.clone();
        for (path, bytes) in &self.untracked {
            assert_eq!(files.insert(path.clone(), bytes.clone()), None);
        }
        Ok(tree(&files))
    }
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Distinct,
    Leaves,
    Parents,
    FileAndDirectory,
    ParentRespelling,
    LeafRespellingWithEdit,
    UntrackedParent,
    UntrackedLeaf,
    RetainedParents,
    RetainedParentAndFile,
    MixedBoundaries,
}

const SHAPES: [Shape; 11] = [
    Shape::Distinct,
    Shape::Leaves,
    Shape::Parents,
    Shape::FileAndDirectory,
    Shape::ParentRespelling,
    Shape::LeafRespellingWithEdit,
    Shape::UntrackedParent,
    Shape::UntrackedLeaf,
    Shape::RetainedParents,
    Shape::RetainedParentAndFile,
    Shape::MixedBoundaries,
];

// Explicit wrapping keeps the deterministic stream identical in every profile.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        self.0 ^ (self.0 >> 32)
    }

    fn bytes(&mut self) -> Vec<u8> {
        format!("seeded value {}\n", self.next()).into_bytes()
    }
}

fn generate(seed: u64, shape: Shape, mut pair: [&str; 2]) -> Scenario {
    let mut dice = Dice(seed);
    let other = if pair == CASE { NORMALIZATION } else { CASE };
    if pair == CASE && matches!(shape, Shape::RetainedParents | Shape::RetainedParentAndFile) {
        pair = CASE_DIRECTORIES;
    }
    if dice.next() & 1 != 0 {
        pair.swap(0, 1);
    }
    let parent = match dice.next() % 3 {
        0 => "",
        1 => "section/",
        _ => "section/subsection/",
    };
    let [left, right] = pair.map(|name| format!("{parent}{name}"));
    let child = |path: &str, side| format!("{path}/{side}");
    // Constrain switches to clean, physically present unchanged source paths.
    // Materialization is *not* a repair of all target paths: missing/dirty
    // unchanged files can be independent of its delta, and `switch` itself has
    // a clean-workspace gate. The parent's standalone regression covers an
    // absent retained subtree; don't use that as a success fixture here.
    let mut source = Files::from([
        ("00-edited".into(), dice.bytes()),
        ("01-removed".into(), dice.bytes()),
        (format!("{parent}kept"), dice.bytes()),
    ]);
    let mut target = source.clone();
    target.insert("00-edited".into(), dice.bytes());
    target.remove("01-removed");
    let mut untracked = Files::from([
        (format!("{parent}personal"), dice.bytes()),
        ("scratch/notes".into(), dice.bytes()),
    ]);
    match shape {
        Shape::Distinct => {
            // Same child spelling in two distinct parent namespaces is fine.
            target.insert(child(&left, "same"), dice.bytes());
            target.insert(format!("{right}-other/same"), dice.bytes());
        }
        Shape::Leaves => {
            let bytes = dice.bytes();
            source.insert(left.clone(), bytes.clone());
            // Untouched, still-present target sibling. Identical bytes do not
            // make these two logical tree entries one namespace entry.
            target.insert(left, bytes.clone());
            target.insert(right, bytes);
        }
        Shape::Parents => {
            target.insert(child(&left, "first"), dice.bytes());
            target.insert(child(&right, "second"), dice.bytes());
        }
        Shape::FileAndDirectory => {
            target.insert(left, dice.bytes());
            target.insert(child(&right, "second"), dice.bytes());
        }
        Shape::ParentRespelling => {
            let bytes = dice.bytes();
            source.insert(child(&left, "tracked"), bytes.clone());
            target.insert(child(&right, "tracked"), bytes);
            untracked.insert(child(&left, "notes"), dice.bytes());
        }
        Shape::LeafRespellingWithEdit => {
            source.insert(left, b"source\n".to_vec());
            target.insert(right, b"target\n".to_vec());
        }
        Shape::UntrackedParent => {
            untracked.insert(child(&left, "notes"), dice.bytes());
            target.insert(child(&right, "tracked"), dice.bytes());
        }
        Shape::UntrackedLeaf => {
            untracked.insert(left, dice.bytes());
            target.insert(right, dice.bytes());
        }
        Shape::RetainedParents => {
            let keep = child(&left, "kept/deep");
            let bytes = dice.bytes();
            source.insert(keep.clone(), bytes.clone());
            target.insert(keep, bytes);
            // The only delta under the retained ancestor is a removal. Its
            // unchanged descendant still reserves the ancestor's spelling.
            source.insert(child(&left, "removed/deep"), dice.bytes());
            target.insert(child(&right, "added/deep"), dice.bytes());
        }
        Shape::RetainedParentAndFile => {
            let keep = child(&left, "kept/deep");
            let bytes = dice.bytes();
            source.insert(keep.clone(), bytes.clone());
            target.insert(keep, bytes);
            // Nothing below the directory is in the delta this time.
            target.insert(right, dice.bytes());
        }
        Shape::MixedBoundaries => {
            // At the shallower boundary a directory collides with a directory;
            // deeper in a separate namespace a leaf collides with a directory.
            // The input pair picks which policy governs the shallower boundary.
            target.insert(child(&left, "first"), dice.bytes());
            target.insert(child(&right, "second"), dice.bytes());
            let [file, directory] = other.map(|name| format!("zz-mixed/{parent}deep/{name}"));
            target.insert(file, dice.bytes());
            target.insert(child(&directory, "leaf"), dice.bytes());
        }
    }
    Scenario {
        source,
        target,
        untracked,
    }
}

fn snapshot(root: &Path) -> Snapshot {
    fn walk(root: &Path, parent: &str, entries: &mut Snapshot) {
        for entry in fs::read_dir(root.join(parent)).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            if parent.is_empty() && name == ".wheat" {
                continue;
            }
            let path = if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            };
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(root, &path, entries);
                entries.insert(path, Entry::Directory);
            } else {
                assert!(kind.is_file(), "unexpected entry {path:?}: {kind:?}");
                entries.insert(path, Entry::File(fs::read(entry.path()).unwrap()));
            }
        }
    }
    let mut entries = Snapshot::new();
    walk(root, "", &mut entries);
    entries
}

/// Author each fixture tree from the empty view without resolving a single
/// repository path through the native filesystem. Use normal publication so
/// `wheat switch --view` can resolve both views through its public CLI.
fn publish_views(workspace: &Path, scenario: &Scenario) -> (ViewId, ViewId) {
    let initial = WorkspaceMetadata::read(workspace).unwrap();
    let repository = local::open(&initial.store.path).unwrap();
    let empty = initial.materialized.unwrap().view;
    local::runtime().unwrap().block_on(async {
        let mutator = PersistedRepositoryMutator::new(
            &repository.objects,
            &repository.content,
            &repository.heads,
        );
        let reader = RepositoryReader::new(&repository.objects, &repository.content);
        let trees = MerkleTreeStore::new(&repository.objects);
        let mut views = Vec::new();
        for (number, files) in [(1, &scenario.source), (2, &scenario.target)] {
            let expected = files
                .iter()
                .map(|(path, bytes)| {
                    (
                        path.clone(),
                        FileValue {
                            kind: FileKind::Regular,
                            content: repository.content.put(bytes).unwrap(),
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>();
            let edits = expected
                .iter()
                .map(|(path, value)| {
                    let edit = EditRecord::new(
                        path,
                        EditOperation::ExactFile {
                            expected: None,
                            replacement: Some(*value),
                        },
                    )
                    .unwrap();
                    (edit.id(), edit)
                })
                .collect::<BTreeMap<_, _>>();
            let proposal = ChangeProposal {
                id: ChangeId::from_bytes([number; 16]),
                metadata: Default::default(),
                revision_metadata: Default::default(),
                dependencies: Default::default(),
                edits: RevisionEdits {
                    transition: EditTransition {
                        added: edits.keys().copied().collect(),
                        ..Default::default()
                    },
                    edits,
                },
            };
            let (prepared, outcome) = mutator
                .create(repository.heads.read().unwrap(), empty, empty, proposal)
                .await
                .unwrap();
            mutator.publish(prepared).await.unwrap();
            let view = reader.view(outcome.resulting_view).await.unwrap();
            let actual = trees
                .walk_files(view.tree, TreeWalkLimits::default())
                .await
                .unwrap()
                .into_iter()
                .map(|file| (file.path, file.value))
                .collect::<BTreeMap<_, _>>();
            assert_eq!(actual, expected, "published exact fixture tree");
            views.push(outcome.resulting_view);
        }
        (views[0], views[1])
    })
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}:\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn check_native(seed: u64, shape: Shape, pair: [&str; 2]) {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let eq = Equivalence::probe(&workspace);
    let scenario = generate(seed, shape, pair);
    let expected = scenario.model(eq);
    let context =
        format!("seed {seed:#x}, {shape:?}, {pair:?}, {eq:?}, {scenario:?}, expected {expected:?}");
    // Nextest shows captured output for failures, including setup failures.
    eprintln!("{context}");
    let wheat = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wheat"));
        cmd.arg("--workspace")
            .arg(&workspace)
            .args(args)
            .env("WHEAT_STORE_HOME", root.path().join("stores"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env_remove("WHEAT_TEST_MATERIALIZATION_FAIL_AFTER");
        cmd
    };
    assert_success(
        &wheat(&["init", workspace.to_str().unwrap()])
            .output()
            .unwrap(),
    );
    let (source_view, target_view) = publish_views(&workspace, &scenario);
    assert_success(
        &wheat(&["switch", "--view", &source_view.to_string()])
            .output()
            .unwrap(),
    );
    assert_eq!(
        snapshot(&workspace),
        tree(&scenario.source),
        "source materialization"
    );
    for (path, bytes) in &scenario.untracked {
        let path = workspace.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }
    let before = scenario.live();
    assert_eq!(snapshot(&workspace), before, "live fixture");
    let control = workspace.join(".wheat");
    let metadata = control.join("workspace.meta");
    let prior = fs::read(&metadata).unwrap();
    let prior_metadata = WorkspaceMetadata::decode(&prior).unwrap();
    assert_eq!(prior_metadata.materialized.unwrap().view, source_view);
    assert_ne!(source_view, target_view);
    // Read the store's durable pin directly; a subsequent CLI call could
    // reconcile it with workspace.meta and mask a preflight side effect.
    let registry =
        WorkspaceRegistry::new(&prior_metadata.store.path, prior_metadata.store.store_id).unwrap();
    let read_pin = || registry.read(prior_metadata.workspace_id).unwrap();
    let prior_pin = read_pin();
    assert_eq!(prior_pin.stable.materialized.unwrap().view, source_view);
    assert!(prior_pin.pending_materialization.is_none());
    assert!(prior_pin.pending_repository_cas.is_none());
    let mut switch = wheat(&["switch", "--view", &target_view.to_string()]);
    if expected.is_err() {
        switch.env("WHEAT_TEST_MATERIALIZATION_FAIL_AFTER", PREFLIGHT);
    }
    let output = switch.output().unwrap();
    match expected {
        Ok(after) => {
            assert_success(&output);
            assert_eq!(
                snapshot(&workspace),
                after,
                "exact stored spellings and contents"
            );
            let metadata = WorkspaceMetadata::read(&workspace).unwrap();
            assert_eq!(
                metadata.materialized.unwrap().view,
                target_view,
                "materialized pin"
            );
            let pin = read_pin();
            assert_eq!(pin.stable.materialized.unwrap().view, target_view);
            assert!(pin.pending_materialization.is_none());
            assert!(pin.pending_repository_cas.is_none());
        }
        Err(reason) => {
            assert!(!output.status.success(), "accepted {reason:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !stderr.contains("injected materialization interruption"),
                "reached {PREFLIGHT}: {stderr}"
            );
            let (diagnostic, other, path) = reason.diagnostic();
            let mentions = |path: &str| {
                let leaf = path.rsplit('/').next().unwrap();
                stderr.contains(&format!("{leaf:?}"))
            };
            assert!(
                stderr.contains(diagnostic) && mentions(path) && other.is_none_or(mentions),
                "wrong refusal for {reason:?}: {stderr}"
            );
            assert_eq!(snapshot(&workspace), before, "preflight changed files");
            assert_eq!(
                fs::read(metadata).unwrap(),
                prior,
                "preflight changed metadata"
            );
            assert_eq!(
                read_pin(),
                prior_pin,
                "preflight changed durable registry pin"
            );
        }
    }
    assert!(!control.join("materialization.json").exists());
    match fs::read_dir(control.join("materialization-transactions")) {
        Ok(mut entries) => assert!(entries.next().is_none(), "left a transaction"),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => panic!("read materialization transactions: {error}"),
    }
}

const SEEDS: [u64; SHAPES.len()] = [
    0x178c, 0xd03f, 0x3d51, 0x7f44, 0x67a4, 0xe917, 0x354b, 0x1001, 0x1289, 0xda71, 0x5a2a,
];

#[test]
fn seeded_model_exercises_independent_equivalence_policies() {
    for (shape, seed) in SHAPES.into_iter().zip(SEEDS) {
        for pair in [CASE, NORMALIZATION] {
            let scenario = generate(seed, shape, pair);
            for case in [false, true] {
                for normalization in [false, true] {
                    let eq = Equivalence {
                        case,
                        normalization,
                    };
                    let aliases = if pair == CASE { case } else { normalization };
                    let refuses = match shape {
                        Shape::Distinct => false,
                        Shape::MixedBoundaries => case || normalization,
                        _ => aliases,
                    };
                    let result = scenario.model(eq);
                    assert_eq!(
                        result.is_err(),
                        refuses,
                        "seed {seed:#x}, {shape:?}, {pair:?}, {eq:?}: {result:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn seeded_native_switches_match_the_model() {
    for (shape, seed) in SHAPES.into_iter().zip(SEEDS) {
        for pair in [CASE, NORMALIZATION] {
            check_native(seed, shape, pair);
        }
    }
}

#[test]
#[ignore = "extended deterministic native matrix; run explicitly on Linux or APFS"]
fn extended_native_switches_match_the_model() {
    let mut dice = Dice(0x42a7_638b_5b6e_d3cd);
    for _ in 0..8 {
        for shape in SHAPES {
            for pair in [CASE, NORMALIZATION] {
                check_native(dice.next(), shape, pair);
            }
        }
    }
}
