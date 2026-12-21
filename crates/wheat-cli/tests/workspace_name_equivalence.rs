#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Materialization must respect the filesystem's name lookups without losing the
//! logical spelling of names in the target tree.

use std::{
    fs::{self, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::git_team::git;

const CASE: [&str; 2] = ["Report.txt", "report.txt"];
const NORMALIZATION: [&str; 2] = ["caf\u{e9}.txt", "cafe\u{301}.txt"];
const CASE_PARENTS: [&str; 2] = ["Reports/left.txt", "reports/right.txt"];
const NORMALIZATION_PARENTS: [&str; 2] = ["caf\u{e9}/left.txt", "cafe\u{301}/right.txt"];

struct Fixture {
    root: tempfile::TempDir,
    source: PathBuf,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let workspace = root.path().join("workspace");
        git(None, &["init", "-b", "main", source.to_str().unwrap()]);
        fs::create_dir(&workspace).unwrap();
        let config = root.path().join("config/wheat");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("config.json"),
            r#"{"format":"wheat-config","version":1,"actor":{"name":"Wheat Test","email":"wheat@example.invalid"}}"#,
        )
        .unwrap();
        Self {
            root,
            source,
            workspace,
        }
    }

    fn git(&self, arguments: &[&str]) -> String {
        git(Some(&self.source), arguments)
    }

    // Build commits from the index without letting Git's worktree lookups or
    // core.precomposeUnicode rewrite the fixture names on the host volume.
    fn commit(&self, parent: Option<&str>, entries: &[(&str, &[u8])]) -> String {
        self.git(&["read-tree", "--empty"]);
        let blob_input = self.root.path().join("blob-input");
        for &(path, bytes) in entries {
            fs::write(&blob_input, bytes).unwrap();
            let blob = self.git(&[
                "hash-object",
                "-w",
                "--no-filters",
                blob_input.to_str().unwrap(),
            ]);
            self.git(&[
                "-c",
                "core.ignoreCase=false",
                "-c",
                "core.precomposeUnicode=false",
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},{path}"),
            ]);
        }
        let tree = self.git(&["write-tree"]);
        let mut arguments = vec!["commit-tree", &tree, "-m", "test tree"];
        if let Some(parent) = parent {
            arguments.extend(["-p", parent]);
        }
        let commit = self.git(&arguments);
        self.git(&["update-ref", "refs/heads/main", &commit]);
        commit
    }

    fn wheat(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wheat"));
        command
            .arg("--workspace")
            .arg(&self.workspace)
            .args(arguments)
            .env("WHEAT_STORE_HOME", self.root.path().join("stores"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"));
        command
    }

    fn import(&self) -> Command {
        self.wheat(&[
            "import",
            self.source.to_str().unwrap(),
            self.workspace.to_str().unwrap(),
            "--branch",
            "refs/heads/main",
        ])
    }
}

fn assert_success(output: Output) {
    assert!(
        output.status.success(),
        "wheat exited with {}:\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Test exclusive creation in a private sibling directory on the same filesystem
/// as the workspace. Probe the actual pair: APFS case-sensitive volumes can still
/// equate Unicode normalization variants, unlike a typical Linux filesystem.
fn names_alias(fixture: &Fixture, [left, right]: [&str; 2]) -> bool {
    let scratch = tempfile::tempdir_in(fixture.workspace.parent().unwrap()).unwrap();
    let probe = |name| scratch.path().join(name);
    fs::write(probe(left), b"probe").unwrap();
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(probe(right))
    {
        Ok(_) => false,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            assert_eq!(fs::read(probe(right)).unwrap(), b"probe");
            true
        }
        Err(error) => panic!("probe {left:?} versus {right:?}: {error}"),
    }
}

fn visible_entries(workspace: &Path) -> Vec<String> {
    let mut entries = fs::read_dir(workspace)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != ".wheat")
        .collect::<Vec<_>>();
    entries.sort_unstable();
    entries
}

/// A successful native rename can be a no-op for equivalent names. Observe the
/// actual entry after trying this exact spelling change on a private fixture.
fn native_rename_changes_spelling(fixture: &Fixture, [before, after]: [&str; 2]) -> bool {
    let scratch = tempfile::tempdir_in(fixture.workspace.parent().unwrap()).unwrap();
    let old = scratch.path().join(before);
    fs::write(&old, b"probe").unwrap();
    let rename = fs::rename(old, scratch.path().join(after));
    let entries = visible_entries(scratch.path());
    match rename {
        Ok(()) if entries == [after] => true,
        Ok(()) => {
            assert_eq!(entries, [before], "unexpected native rename result");
            false
        }
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::AlreadyExists
                    | ErrorKind::DirectoryNotEmpty
                    | ErrorKind::InvalidInput
                    | ErrorKind::Unsupported
            ) =>
        {
            assert_eq!(entries, [before]);
            false
        }
        Err(error) => panic!("native rename probe {before:?} to {after:?}: {error}"),
    }
}

fn assert_no_materialization_intent(workspace: &Path) {
    assert!(!workspace.join(".wheat/materialization.json").exists());
    let transactions = workspace.join(".wheat/materialization-transactions");
    match fs::read_dir(transactions) {
        Ok(mut entries) => assert!(
            entries.next().is_none(),
            "left a materialization transaction"
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => panic!("read materialization transactions: {error}"),
    }
}

fn assert_preflight_refusal(output: Output, names: [&str; 2]) -> String {
    assert!(!output.status.success(), "accepted aliased names {names:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        !stderr.contains("injected materialization interruption"),
        "reached the end of preflight despite aliased names {names:?}: {stderr}"
    );
    for name in names {
        // Diagnostics may quote names with Rust's debug escaping.
        let quoted = format!("{name:?}");
        assert!(
            stderr.contains(name) || stderr.contains(&quoted[1..quoted.len() - 1]),
            "missing {name:?} in error: {stderr}"
        );
    }
    stderr
}

const RENAME_CONTENTS: &[u8] = b"unchanged text\0\xff\n";

fn interrupt_at(command: &mut Command, checkpoint: &str) {
    command
        .env("WHEAT_TEST_MATERIALIZATION_FAIL_AFTER", checkpoint)
        .env("WHEAT_TEST_MATERIALIZATION_FAIL_MODE", "exit");
}

fn assert_case_only_rename([before, after]: [&str; 2], child: Option<&str>, crash: bool) {
    let fixture = Fixture::new();
    let aliases = names_alias(&fixture, [before, after]);
    let can_rename =
        !aliases || (child.is_none() && native_rename_changes_spelling(&fixture, [before, after]));
    let [old_path, new_path] = [before, after].map(|name| match child {
        Some(child) => format!("{name}/{child}"),
        None => name.to_owned(),
    });
    let parent = fixture.commit(None, &[(&old_path, RENAME_CONTENTS)]);
    assert_success(fixture.import().output().unwrap());
    assert_eq!(visible_entries(&fixture.workspace), [before]);
    assert_eq!(
        fs::read(fixture.workspace.join(&old_path)).unwrap(),
        RENAME_CONTENTS
    );

    let metadata = fixture.workspace.join(".wheat/workspace.meta");
    let old_metadata = fs::read(&metadata).unwrap();
    if aliases && child.is_some() {
        fs::write(
            fixture.workspace.join(before).join("untracked.txt"),
            b"keep me\n",
        )
        .unwrap();
    }
    fixture.commit(Some(&parent), &[(&new_path, RENAME_CONTENTS)]);
    let mut pull = fixture.wheat(&["pull", fixture.source.to_str().unwrap()]);
    if !can_rename {
        pull.env(
            "WHEAT_TEST_MATERIALIZATION_FAIL_AFTER",
            "preflight-complete",
        );
    } else if crash && aliases {
        interrupt_at(&mut pull, "spelling-renamed");
    }
    let output = pull.output().unwrap();
    if !can_rename {
        let stderr = assert_preflight_refusal(output, [before, after]);
        assert!(
            stderr.contains("rename"),
            "missing rename explanation: {stderr}"
        );
        if child.is_some() {
            assert!(
                stderr.contains("manually"),
                "missing manual rename guidance: {stderr}"
            );
        } else {
            assert!(
                stderr.contains("cannot")
                    || stderr.contains("not support")
                    || stderr.contains("no-op"),
                "missing reason native rename was refused: {stderr}"
            );
        }
        assert_eq!(visible_entries(&fixture.workspace), [before]);
        assert_eq!(
            fs::read(fixture.workspace.join(&old_path)).unwrap(),
            RENAME_CONTENTS
        );
        assert_eq!(fs::read(&metadata).unwrap(), old_metadata);
        assert_no_materialization_intent(&fixture.workspace);
        if child.is_some() {
            let (_, guidance) = stderr
                .split_once("wheat switch main --frontier ")
                .unwrap_or_else(|| panic!("refused pull did not give switch guidance: {stderr}"));
            // The contextual error chain can append punctuation and another
            // cause to the command; only the hexadecimal ID belongs in argv.
            let suffix = guidance.trim_start_matches(|c: char| c.is_ascii_hexdigit());
            let frontier = &guidance[..guidance.len() - suffix.len()];
            assert_eq!(
                frontier.len(),
                64,
                "missing or invalid recorded frontier: {stderr}"
            );
            // Spell the manual rename in two steps, so it also works on systems
            // where a native directory rename between aliases is a no-op.
            let intermediate = fixture.workspace.join("manual-rename-intermediate");
            fs::rename(fixture.workspace.join(before), &intermediate).unwrap();
            fs::rename(intermediate, fixture.workspace.join(after)).unwrap();
            assert_success(
                fixture
                    .wheat(&["switch", "main", "--frontier", frontier])
                    .output()
                    .unwrap(),
            );
            assert_eq!(visible_entries(&fixture.workspace), [after]);
            assert_eq!(
                fs::read(fixture.workspace.join(&new_path)).unwrap(),
                RENAME_CONTENTS
            );
            assert_eq!(
                fs::read(fixture.workspace.join(after).join("untracked.txt")).unwrap(),
                b"keep me\n"
            );
            assert_ne!(fs::read(&metadata).unwrap(), old_metadata);
            assert_no_materialization_intent(&fixture.workspace);
        }
        return;
    }
    if crash && aliases {
        assert_eq!(
            output.status.code(),
            Some(86),
            "did not interrupt immediately after native spelling rename:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(visible_entries(&fixture.workspace), [after]);
        assert_eq!(
            fs::read(fixture.workspace.join(&new_path)).unwrap(),
            RENAME_CONTENTS
        );
        assert_eq!(
            fs::read(&metadata).unwrap(),
            old_metadata,
            "target published before recovery"
        );
        assert!(
            fixture
                .workspace
                .join(".wheat/materialization.json")
                .is_file()
        );
        let status = fixture
            .wheat(&["--format=json", "status"])
            .output()
            .unwrap();
        let document: serde_json::Value =
            serde_json::from_slice(&status.stdout).unwrap_or_default();
        assert_success(status);
        assert_eq!(
            document["result"]["changes"],
            serde_json::json!([]),
            "{document:#}"
        );
        assert_eq!(
            document["result"]["authority_advanced"], false,
            "{document:#}"
        );
    } else {
        assert_success(output);
    }

    // A lookup alone cannot tell whether the directory entry was renamed.
    assert_eq!(visible_entries(&fixture.workspace), [after]);
    assert_eq!(
        fs::read(fixture.workspace.join(new_path)).unwrap(),
        RENAME_CONTENTS
    );
    if let Some(child) = child {
        assert_eq!(visible_entries(&fixture.workspace.join(after)), [child]);
    }
    let old_lookup = fs::read(fixture.workspace.join(old_path));
    if aliases {
        assert_eq!(old_lookup.unwrap(), RENAME_CONTENTS);
    } else {
        assert_eq!(old_lookup.unwrap_err().kind(), ErrorKind::NotFound);
    }
    assert_no_materialization_intent(&fixture.workspace);
}

#[test]
fn case_only_rename_preserves_bytes_and_the_target_directory_entry_spelling() {
    assert_case_only_rename(CASE, None, false);
}

#[test]
fn case_only_parent_rename_refuses_aliases_then_accepts_manual_rename() {
    assert_case_only_rename(["Reports", "reports"], Some("tracked.txt"), false);
}

#[test]
fn interrupted_native_spelling_rename_recovers_to_the_exact_target_entry() {
    // A byte-exact volume has no native alias to recover: assert its ordinary
    // transition succeeds. An aliasing volume must exercise recovery or refuse
    // before intent, according to the actual native rename probe.
    assert_case_only_rename(CASE, None, true);
}

#[test]
fn materialization_does_not_adopt_an_untracked_leaf_under_an_alias() {
    let fixture = Fixture::new();
    let [untracked, target] = CASE;
    let aliases = names_alias(&fixture, CASE);
    let parent = fixture.commit(None, &[("tracked.txt", b"pinned bytes\n")]);
    assert_success(fixture.import().output().unwrap());
    fs::write(fixture.workspace.join(untracked), RENAME_CONTENTS).unwrap();
    let metadata = fixture.workspace.join(".wheat/workspace.meta");
    let old_metadata = fs::read(&metadata).unwrap();
    // Even if the equivalent untracked file holds exactly the target value,
    // it cannot satisfy the requested path or be renamed as a tracked preimage.
    fixture.commit(
        Some(&parent),
        &[
            ("tracked.txt", b"updated bytes\n"),
            (target, RENAME_CONTENTS),
        ],
    );
    let mut pull = fixture.wheat(&["pull", fixture.source.to_str().unwrap()]);
    if aliases {
        pull.env(
            "WHEAT_TEST_MATERIALIZATION_FAIL_AFTER",
            "preflight-complete",
        );
    }
    let output = pull.output().unwrap();
    if aliases {
        assert_preflight_refusal(output, CASE);
        assert_eq!(
            visible_entries(&fixture.workspace),
            [untracked, "tracked.txt"]
        );
        assert_eq!(fs::read(&metadata).unwrap(), old_metadata);
        assert_eq!(
            fs::read(fixture.workspace.join("tracked.txt")).unwrap(),
            b"pinned bytes\n"
        );
    } else {
        assert_success(output);
        assert_eq!(
            visible_entries(&fixture.workspace),
            [untracked, target, "tracked.txt"]
        );
        assert_eq!(
            fs::read(fixture.workspace.join(target)).unwrap(),
            RENAME_CONTENTS
        );
        assert_eq!(
            fs::read(fixture.workspace.join("tracked.txt")).unwrap(),
            b"updated bytes\n"
        );
    }
    assert_eq!(
        fs::read(fixture.workspace.join(untracked)).unwrap(),
        RENAME_CONTENTS
    );
    assert_no_materialization_intent(&fixture.workspace);
}

#[test]
fn native_spelling_rename_preserves_concurrently_replaced_source_bytes() {
    let fixture = Fixture::new();
    let [before, after] = CASE;
    if !names_alias(&fixture, CASE) || !native_rename_changes_spelling(&fixture, CASE) {
        // There is no native spelling-rename race on this volume. The other
        // rename regressions exercise its ordinary transition or safe refusal.
        return;
    }
    let parent = fixture.commit(None, &[(before, RENAME_CONTENTS)]);
    assert_success(fixture.import().output().unwrap());
    let metadata = fixture.workspace.join(".wheat/workspace.meta");
    let old_metadata = fs::read(&metadata).unwrap();
    fixture.commit(Some(&parent), &[(after, RENAME_CONTENTS)]);

    let pause = fixture.root.path().join("pause-before-rename");
    let reached = pause.with_extension("reached");
    fs::write(&pause, b"wait").unwrap();
    let mut pull = fixture
        .wheat(&["pull", fixture.source.to_str().unwrap()])
        .env(
            "WHEAT_TEST_MATERIALIZATION_PAUSE_AT",
            "before-spelling-rename",
        )
        .env("WHEAT_TEST_MATERIALIZATION_PAUSE_FILE", &pause)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !reached.exists() {
        if pull.try_wait().unwrap().is_some() {
            let output = pull.wait_with_output().unwrap();
            panic!(
                "pull exited before native rename pause: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        if Instant::now() >= deadline {
            pull.kill().unwrap();
            pull.wait().unwrap();
            panic!("pull failed to reach native rename pause");
        }
        thread::sleep(Duration::from_millis(2));
    }
    let replacement = fixture.root.path().join("replacement");
    let concurrent_bytes = b"editor replaced the file\n";
    let replaced = fs::write(&replacement, concurrent_bytes)
        .and_then(|()| fs::rename(replacement, fixture.workspace.join(before)));
    fs::remove_file(pause).unwrap();
    let output = pull.wait_with_output().unwrap();
    replaced.unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "pull accepted replacement bytes: {stderr}"
    );
    assert!(
        stderr.contains("preserved"),
        "missing preserve diagnostic: {stderr}"
    );
    assert_eq!(visible_entries(&fixture.workspace), [after]);
    assert_eq!(
        fs::read(fixture.workspace.join(after)).unwrap(),
        concurrent_bytes
    );
    assert_eq!(fs::read(&metadata).unwrap(), old_metadata);
}

fn assert_initial_target_paths([left, right]: [&str; 2]) {
    let fixture = Fixture::new();
    let names = [left, right].map(|path| path.split('/').next().unwrap());
    let aliases = names_alias(&fixture, names);
    // Include a nonconflicting first path so a partial install is visible.
    let entries: [(&str, &[u8]); 3] = [
        ("00-unrelated.txt", b"unrelated\n"),
        (left, b"left\n"),
        (right, b"right\n"),
    ];
    fixture.commit(None, &entries);
    let mut command = fixture.import();
    if aliases {
        // Catch a collision check that runs only after the journal or install
        // starts, even if it would otherwise roll everything back.
        command.env(
            "WHEAT_TEST_MATERIALIZATION_FAIL_AFTER",
            "preflight-complete",
        );
    }
    let output = command.output().unwrap();
    if aliases {
        assert_preflight_refusal(output, names);
        assert!(visible_entries(&fixture.workspace).is_empty());
        assert_no_materialization_intent(&fixture.workspace);
    } else {
        assert_success(output);
        let mut expected = [entries[0].0, names[0], names[1]];
        expected.sort_unstable();
        assert_eq!(visible_entries(&fixture.workspace), expected);
        for (path, bytes) in entries {
            assert_eq!(fs::read(fixture.workspace.join(path)).unwrap(), bytes);
        }
    }
}

#[test]
fn initial_target_rejects_case_collisions_before_materialization() {
    assert_initial_target_paths(CASE);
}

#[test]
fn initial_target_rejects_normalization_collisions_before_materialization() {
    assert_initial_target_paths(NORMALIZATION);
}

#[test]
fn initial_target_rejects_case_aliases_in_parent_components() {
    assert_initial_target_paths(CASE_PARENTS);
}

#[test]
fn initial_target_rejects_normalization_aliases_in_parent_components() {
    assert_initial_target_paths(NORMALIZATION_PARENTS);
}
#[test]
fn absent_source_parent_does_not_hide_retained_target_parent() {
    for [before, after] in [["Reports", "reports"], ["caf\u{e9}", "cafe\u{301}"]] {
        let fixture = Fixture::new();
        if !names_alias(&fixture, [before, after]) {
            continue;
        }
        let keep = format!("{before}/keep");
        let drop = format!("{before}/drop");
        fixture.commit(None, &[(&keep, b"keep"), (&drop, b"drop")]);
        assert_success(fixture.import().output().unwrap());
        fs::remove_dir_all(fixture.workspace.join(before)).unwrap();
        let metadata = fixture.workspace.join(".wheat/workspace.meta");
        let old = fs::read(&metadata).unwrap();
        // Pull can reject dirty tracked paths before the planner runs. Exercise
        // the shared materialization boundary directly.
        use wheat_client::{
            discovery::resolve_context, dot_git::DotGitGate, local, materialization,
        };
        use wheat_core::{ContentId, DirectoryEntry, DirectoryNode, FileKind, FileValue};
        use wheat_store::{MerkleTreeStore, PublicationStore as _};
        let mut context = resolve_context(&fixture.workspace, None).unwrap();
        let repository = local::open(&context.store_root).unwrap();
        let trees = MerkleTreeStore::new(&repository.objects);
        let head = repository.heads.read().unwrap();
        let basis = context.workspace.basis;
        let error = local::runtime().unwrap().block_on(async {
            let file = DirectoryEntry::File(FileValue {
                content: ContentId::of(b"keep"),
                kind: FileKind::Regular,
            });
            let kept = trees
                .write_node(&DirectoryNode::new([("keep".into(), file)]).unwrap())
                .await
                .unwrap();
            let added = trees
                .write_node(&DirectoryNode::new([("new".into(), file)]).unwrap())
                .await
                .unwrap();
            let target = trees
                .write_node(
                    &DirectoryNode::new([
                        (before.into(), DirectoryEntry::Directory(kept)),
                        (after.into(), DirectoryEntry::Directory(added)),
                    ])
                    .unwrap(),
                )
                .await
                .unwrap();
            materialization::materialize(
                &context.root,
                &repository,
                &mut context.workspace,
                head,
                Some("main".into()),
                basis,
                None,
                target,
                DotGitGate::Refuse,
            )
            .await
            .unwrap_err()
        });
        let message = format!("{error:#}");
        assert!(
            message.contains("workspace name collision")
                && message.contains(&format!("{before:?}"))
                && message.contains(&format!("{after:?}")),
            "{message}"
        );
        assert!(visible_entries(&fixture.workspace).is_empty());
        assert_eq!(fs::read(&metadata).unwrap(), old);
        assert_no_materialization_intent(&fixture.workspace);
    }
}

#[test]
fn manually_respelled_leaf_is_adopted_without_mutation() {
    for pair @ [before, after] in [CASE, NORMALIZATION] {
        let fixture = Fixture::new();
        if !names_alias(&fixture, pair) {
            continue;
        }
        let parent = fixture.commit(None, &[(before, RENAME_CONTENTS)]);
        assert_success(fixture.import().output().unwrap());
        let metadata = fixture.workspace.join(".wheat/workspace.meta");
        let old = fs::read(&metadata).unwrap();
        let intermediate = fixture.workspace.join("manual-rename-intermediate");
        fs::rename(fixture.workspace.join(before), &intermediate).unwrap();
        let live = fixture.workspace.join(after);
        fs::rename(intermediate, &live).unwrap();
        // A hardlink proves adoption keeps the actual leaf rather than replacing
        // it with newly staged bytes. Its independent spelling is untracked.
        let sibling = fixture.workspace.join("untracked.txt");
        fs::hard_link(&live, &sibling).unwrap();
        fixture.commit(Some(&parent), &[(after, RENAME_CONTENTS)]);
        let mut pull = fixture.wheat(&["pull", fixture.source.to_str().unwrap()]);
        interrupt_at(&mut pull, "journal-created");
        let output = pull.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(86),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&metadata).unwrap(), old);
        assert_success(fixture.wheat(&["status"]).output().unwrap());
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(
            fs::metadata(&live).unwrap().ino(),
            fs::metadata(&sibling).unwrap().ino()
        );
        assert_eq!(fs::read(&sibling).unwrap(), RENAME_CONTENTS);
        let mut expected = [after, "untracked.txt"];
        expected.sort_unstable();
        assert_eq!(visible_entries(&fixture.workspace), expected);
        assert_ne!(fs::read(&metadata).unwrap(), old);
        assert_no_materialization_intent(&fixture.workspace);
    }
}
