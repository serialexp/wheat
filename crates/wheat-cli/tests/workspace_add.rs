#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    fs,
    process::{Command, Output},
};

use sandbox::{Sandbox, sandbox};
use wheat_client::workspace_metadata::WorkspaceMetadata;
use wheat_client::workspace_registry::{WorkspacePin, WorkspaceRegistry};
use wheat_core::{
    CONTENT_ENVELOPE_HEADER_ENCODED_SIZE, ContentId, ContentManifestEntries,
    encode_content_chunk_manifest,
};
use wheat_store::{ContentStoreError, MerkleTreeStore, PackedObjectStore};

use crate::sandbox;

/// Diffs here must come out whole however busy the machine is.
const DIFF_TIME_LIMIT: &str = "--time-limit-ms=600000";

fn wheat_command(root: &std::path::Path, arguments: &[&str]) -> Command {
    let mut adjusted = arguments.to_vec();
    if adjusted.first() == Some(&"init") && adjusted.len() == 1 {
        adjusted.push(root.to_str().unwrap());
    }
    let is_new = adjusted.starts_with(&["change", "new"]);
    let is_add = adjusted.first() == Some(&"add");
    if (is_new || is_add)
        && !adjusted
            .iter()
            .any(|argument| *argument == "--message" || *argument == "-m")
    {
        adjusted.extend(["--message", "test revision"]);
    }
    let config_home = root.parent().unwrap().join(format!(
        ".{}-test-config",
        root.file_name().unwrap().to_string_lossy()
    ));
    let config_directory = config_home.join("wheat");
    std::fs::create_dir_all(&config_directory).unwrap();
    std::fs::write(
        config_directory.join("config.json"),
        r#"{"format":"wheat-config","version":1,"actor":{"name":"Wheat Test","email":"wheat@example.invalid"}}"#,
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_wheat"));
    command
        .arg("--workspace")
        .arg(root)
        .args(adjusted)
        .env(
            "WHEAT_STORE_HOME",
            root.parent().unwrap().join(format!(
                ".{}-test-stores",
                root.file_name().unwrap().to_string_lossy()
            )),
        )
        .env("XDG_CONFIG_HOME", config_home);
    command
}

fn wheat(root: &std::path::Path, arguments: &[&str]) -> Output {
    wheat_command(root, arguments)
        .output()
        .expect("wheat command runs")
}
fn store_path(root: &std::path::Path) -> std::path::PathBuf {
    let home = root.parent().unwrap().join(format!(
        ".{}-test-stores",
        root.file_name().unwrap().to_string_lossy()
    ));
    std::fs::read_dir(home)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap()
}

fn ok(root: &std::path::Path, arguments: &[&str]) -> Output {
    let output = wheat(root, arguments);
    assert!(
        output.status.success(),
        "command {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}
fn field(output: &Output, name: &str) -> String {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name} ")))
        .unwrap()
        .to_owned()
}

fn ids(output: &Output, name: &str) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .map(|line| line.split_whitespace().map(str::to_owned).collect())
        .unwrap()
}

fn subsumed(output: &Output) -> Vec<(String, String)> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let words = line.split_whitespace().collect::<Vec<_>>();
            (words.len() == 4 && words[0] == "subsumed" && words[2] == "->")
                .then(|| (words[1].to_owned(), words[3].to_owned()))
        })
        .collect()
}

/// The `before` context `edits` printed for the edit `id`.
fn edit_before(output: &Output, id: &str) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .find(|line| line.starts_with(id))
        .unwrap_or_else(|| panic!("no edit {id} in {stdout}"));
    let start = line.find(" before=").expect("a guarded-text edit") + " before=".len();
    let end = line.find(" expected=").expect("a guarded-text edit");
    line[start..end].to_owned()
}

fn edit_ids(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let id = words.next()?;
            (words.next() == Some("file")).then(|| id.to_owned())
        })
        .collect()
}

fn setup() -> (Sandbox, String, String) {
    let dir = sandbox();
    ok(dir.path(), &["init"]);
    let base = ok(
        dir.path(),
        &[
            "change",
            "new",
            "--path",
            "file",
            "--value",
            "top\nfoo\nbottom\n",
        ],
    );
    let child = ok(
        dir.path(),
        &[
            "change",
            "new",
            "--depends-on",
            &field(&base, "change"),
            "--path",
            "file",
            "--expected",
            "top\nfoo\nbottom\n",
            "--value",
            "top\nbar\nbottom\n",
        ],
    );
    (dir, field(&child, "change"), field(&child, "revision"))
}

#[test]
fn repeated_add_normalizes_against_retained_authored_base_and_supports_undo() {
    let (dir, change, first) = setup();
    fs::write(dir.path().join("file"), "top\nbaz\nbottom\n").unwrap();
    let second = ok(
        dir.path(),
        &["add", "--change", &change, "--predecessor", &first, "file"],
    );
    let second_revision = field(&second, "revision");
    let shown = ok(dir.path(), &["edits", "--revision", &second_revision]);
    let text = String::from_utf8_lossy(&shown.stdout);
    assert!(text.contains("guarded-text"));
    assert!(text.contains("transition preserved="));

    // Reopen through a new process and prove all guarded fragments were retained.
    fs::write(dir.path().join("file"), "top\nfoo\nbottom\n").unwrap();
    let undone = ok(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &second_revision,
            "file",
        ],
    );
    let undo_revision = field(&undone, "revision");
    let shown = ok(dir.path(), &["edits", "--revision", &undo_revision]);
    assert!(String::from_utf8_lossy(&shown.stdout).contains("transition"));
}

#[test]
fn appending_to_a_file_twice_in_one_change_keeps_both_lines() {
    let (dir, change, first) = setup();
    fs::write(dir.path().join("file"), "top\nbar\nbottom\nv1\n").unwrap();
    let second = ok(
        dir.path(),
        &["add", "--change", &change, "--predecessor", &first, "file"],
    );
    fs::write(dir.path().join("file"), "top\nbar\nbottom\nv1\nv2\n").unwrap();
    ok(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &field(&second, "revision"),
            "file",
        ],
    );
    let status = ok(dir.path(), &["--format=json", "status"]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(
        status["result"]["changes"],
        serde_json::json!([]),
        "{status}"
    );
}

#[test]
fn independent_guarded_components_have_exact_lineage_and_undo_has_none() {
    let dir = sandbox();
    ok(dir.path(), &["init"]);
    let base_text = "zero\none\ntwo\nthree\nfour\n";
    let first_text = "zero\nONE\ntwo\nthree\nfour\n";
    let second_text = "zero\nONE\ntwo\nthree\nFOUR\n";
    let workspace = "zero\nUNO\ntwo\nthree\nCUATRO\n";
    let base = ok(
        dir.path(),
        &["change", "new", "--path", "file", "--value", base_text],
    );
    let first = ok(
        dir.path(),
        &[
            "change",
            "new",
            "--depends-on",
            &field(&base, "change"),
            "--path",
            "file",
            "--expected",
            base_text,
            "--value",
            first_text,
        ],
    );
    // Add the second authored fragment through the workspace so the predecessor
    // contains two independent guarded edits on this one path.
    fs::write(dir.path().join("file"), second_text).unwrap();
    let second = ok(
        dir.path(),
        &[
            "add",
            "--change",
            &field(&first, "change"),
            "--predecessor",
            &field(&first, "revision"),
            "--guard",
            "file:19:24",
            "file",
        ],
    );
    let change = field(&first, "change");
    let predecessor = field(&second, "revision");
    let old = ok(dir.path(), &["edits", "--revision", &predecessor]);
    let old_ids = edit_ids(&old);
    assert_eq!(old_ids.len(), 2);

    fs::write(dir.path().join("file"), workspace).unwrap();
    let added = ok(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &predecessor,
            "file",
        ],
    );
    let revision = field(&added, "revision");
    let shown = ok(dir.path(), &["edits", "--revision", &revision]);
    let replacement_ids = edit_ids(&shown);
    assert_eq!(replacement_ids.len(), 2);
    assert_eq!(ids(&shown, "preserved"), Vec::<String>::new());
    assert_eq!(ids(&shown, "removed"), old_ids);
    assert_eq!(ids(&shown, "added"), replacement_ids);
    // Each old edit is subsumed by exactly one new edit, the one at the same place
    // in the file, whichever way their IDs sort.
    let pairs = subsumed(&shown);
    let mut sources = pairs.iter().map(|(old, _)| old.clone()).collect::<Vec<_>>();
    let mut targets = pairs.iter().map(|(_, new)| new.clone()).collect::<Vec<_>>();
    sources.sort();
    targets.sort();
    assert_eq!(sources, ids(&shown, "removed"));
    assert_eq!(targets, ids(&shown, "added"));
    assert_ne!(
        edit_before(&old, &old_ids[0]),
        edit_before(&old, &old_ids[1])
    );
    for (old_id, new_id) in &pairs {
        assert_eq!(edit_before(&old, old_id), edit_before(&shown, new_id));
    }

    fs::write(dir.path().join("file"), base_text).unwrap();
    let undone = ok(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &revision,
            "file",
        ],
    );
    let undo = ok(
        dir.path(),
        &["edits", "--revision", &field(&undone, "revision")],
    );
    assert_eq!(ids(&undo, "removed"), replacement_ids);
    assert_eq!(ids(&undo, "added"), Vec::<String>::new());
    assert!(subsumed(&undo).is_empty());

    fs::write(dir.path().join("file"), workspace).unwrap();
    let reintroduced = ok(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &field(&undone, "revision"),
            "file",
        ],
    );
    let reintroduced = ok(
        dir.path(),
        &["edits", "--revision", &field(&reintroduced, "revision")],
    );
    assert_eq!(ids(&reintroduced, "added"), replacement_ids);
    assert!(subsumed(&reintroduced).is_empty());
}

#[test]
fn only_selected_paths_are_read_and_workspace_is_never_overwritten() {
    let (dir, change, predecessor) = setup();
    fs::write(dir.path().join("file"), "top\nbaz\nbottom\n").unwrap();
    fs::write(dir.path().join("dirty"), b"do not touch").unwrap();
    ok(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &predecessor,
            "file",
        ],
    );
    assert_eq!(
        fs::read(dir.path().join("file")).unwrap(),
        b"top\nbaz\nbottom\n"
    );
    assert_eq!(fs::read(dir.path().join("dirty")).unwrap(), b"do not touch");
}

#[test]
fn stale_or_invalid_add_leaves_published_head_unchanged() {
    let (dir, change, predecessor) = setup();
    fs::write(dir.path().join("file"), "top\nbaz\nbottom\n").unwrap();
    let head_path = store_path(dir.path()).join("repository.head");
    let head = fs::read(&head_path).unwrap();
    let failed = wheat(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "file",
        ],
    );
    assert!(!failed.status.success());
    assert_eq!(fs::read(&head_path).unwrap(), head);

    let failed = wheat(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &predecessor,
            "--guard",
            "file:999:1000",
            "file",
        ],
    );
    assert!(!failed.status.success());
    assert_eq!(fs::read(&head_path).unwrap(), head);
}

#[test]
fn add_recovers_pending_restore_before_capturing_workspace_bytes() {
    let (dir, change, predecessor) = setup();
    ok(dir.path(), &["materialize"]);
    fs::write(dir.path().join("file"), "discarded workspace bytes\n").unwrap();
    let interrupted = wheat_command(dir.path(), &["restore", "file"])
        .env(
            "WHEAT_TEST_MATERIALIZATION_FAIL_AFTER",
            "completion-persisted",
        )
        .env("WHEAT_TEST_MATERIALIZATION_FAIL_MODE", "sigkill")
        .output()
        .unwrap();
    assert!(!interrupted.status.success());
    assert!(dir.path().join(".wheat/materialization.json").exists());

    // The add finishes the restore first, so it captures the restored file, which is
    // what the change has: nothing to add. Capturing the discarded bytes would have
    // made a revision.
    let added = wheat(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &predecessor,
            "file",
        ],
    );
    assert!(!added.status.success());
    assert!(
        String::from_utf8_lossy(&added.stderr).contains("nothing to add"),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert_eq!(
        fs::read(dir.path().join("file")).unwrap(),
        b"top\nbar\nbottom\n"
    );
    assert!(!dir.path().join(".wheat/materialization.json").exists());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn add_holds_the_workspace_operation_lock_across_capture_and_publication() {
    use std::os::fd::AsRawFd as _;

    let (dir, change, predecessor) = setup();
    fs::write(dir.path().join("file"), "top\nbaz\nbottom\n").unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.path().join(".wheat/workspace.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let head_path = store_path(dir.path()).join("repository.head");
    let head = fs::read(&head_path).unwrap();

    let blocked = wheat(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &predecessor,
            "file",
        ],
    );
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("workspace is locked"));
    assert_eq!(fs::read(head_path).unwrap(), head);
}

#[test]
fn a_directory_and_a_file_trade_places_in_one_revision() {
    let dir = sandbox();
    let root = dir.path();
    ok(root, &["init"]);
    ok(root, &["change", "new", "-m", "shapes"]);
    fs::create_dir(root.join("dir")).unwrap();
    fs::write(root.join("dir/x"), "x\n").unwrap();
    fs::write(root.join("dir/y"), "y\n").unwrap();
    fs::write(root.join("node"), "leaf\n").unwrap();
    ok(root, &["add", "dir/x", "dir/y", "node"]);

    ok(root, &["change", "new", "-m", "trade"]);
    fs::remove_dir_all(root.join("dir")).unwrap();
    fs::write(root.join("dir"), "now a file\n").unwrap();
    fs::remove_file(root.join("node")).unwrap();
    fs::create_dir(root.join("node")).unwrap();
    fs::write(root.join("node/child"), "child\n").unwrap();

    // Paths below a file, and a file replaced by a directory, read as deleted.
    let status = String::from_utf8(ok(root, &["status"]).stdout).unwrap();
    for deleted in ["deleted dir/x", "deleted dir/y", "deleted node"] {
        assert!(status.lines().any(|line| line == deleted), "{status}");
    }

    let added = String::from_utf8(
        ok(
            root,
            &["add", "dir", "dir/x", "dir/y", "node", "node/child"],
        )
        .stdout,
    )
    .unwrap();
    assert!(!added.contains("diverged"), "{added}");
    assert!(!added.contains("materialize"), "{added}");

    let status = String::from_utf8(ok(root, &["status"]).stdout).unwrap();
    assert!(status.contains("tracked changes: 0"), "{status}");
    assert!(!status.contains("untracked"), "{status}");
    ok(root, &["validate"]);
    let shown = |path: &str| {
        String::from_utf8(ok(root, &["diff", DIFF_TIME_LIMIT, "--", path]).stdout).unwrap()
    };
    assert!(shown("dir").is_empty() && shown("node/child").is_empty());
}

#[test]
fn explicit_guard_ranges_use_canonical_lf_byte_offsets() {
    let dir = sandbox();
    ok(dir.path(), &["init"]);
    let base_text = "zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n";
    let child_text = "zero\nONE\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n";
    let workspace = "zero\nONE\ntwo\nthree\nfour\nfive\nsix\nseven\nEXTRA\neight\nnine\n";
    let base = ok(
        dir.path(),
        &["change", "new", "--path", "file", "--value", base_text],
    );
    let child = ok(
        dir.path(),
        &[
            "change",
            "new",
            "--depends-on",
            &field(&base, "change"),
            "--path",
            "file",
            "--expected",
            base_text,
            "--value",
            child_text,
        ],
    );
    let change = field(&child, "change");
    let predecessor = field(&child, "revision");
    // Coordinates are bytes in canonical LF content. The explicit range includes
    // the inserted `EXTRA` line and uniquely mapped neighboring context (33..50).
    fs::write(dir.path().join("file"), workspace).unwrap();
    let added = ok(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &predecessor,
            "--guard",
            "file:33:49",
            "file",
        ],
    );
    let shown = ok(
        dir.path(),
        &["edits", "--revision", &field(&added, "revision")],
    );
    assert!(String::from_utf8_lossy(&shown.stdout).contains("guarded-text"));
}

/// `len` bytes that do not repeat, from `seed`.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        })
        .collect()
}

/// Files over 1 MiB in the store: the chunks of long blobs.
fn long_store_files(root: &std::path::Path) -> std::collections::BTreeSet<std::path::PathBuf> {
    let mut found = std::collections::BTreeSet::new();
    let mut pending = vec![store_path(root)];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.len() > 1 << 20 {
                found.insert(entry.path());
            }
        }
    }
    found
}

fn add(dir: &Sandbox, change: &str, predecessor: &str, path: &str) -> String {
    let added = ok(
        dir.path(),
        &[
            "add",
            "--change",
            change,
            "--predecessor",
            predecessor,
            path,
        ],
    );
    field(&added, "revision")
}

fn shown_edits(dir: &Sandbox, revision: &str) -> String {
    let shown = ok(dir.path(), &["edits", "--revision", revision]);
    String::from_utf8_lossy(&shown.stdout).into_owned()
}

#[test]
fn a_file_past_the_guarded_bound_is_added_whole_through_the_store() {
    const LONG: usize = 20 << 20;
    let (dir, change, first) = setup();
    let mut long = noise(1, LONG);
    fs::write(dir.path().join("long.bin"), &long).unwrap();
    let second = add(&dir, &change, &first, "long.bin");
    assert!(shown_edits(&dir, &second).contains("exact-file"));
    let stored = long_store_files(dir.path());
    // Stored as chunks of at most 4 MiB, so as several files.
    assert!(stored.len() >= 4, "{} long files", stored.len());
    let status = ok(dir.path(), &["status"]);
    assert!(
        !String::from_utf8_lossy(&status.stdout).contains("untracked long.bin"),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );

    // A one-byte edit stores only the chunks around it.
    long[LONG / 2] ^= 0xff;
    fs::write(dir.path().join("long.bin"), &long).unwrap();
    let third = add(&dir, &change, &second, "long.bin");
    let added = long_store_files(dir.path()).len() - stored.len();
    assert!((1..=2).contains(&added), "{added} new long files");

    // A guard cannot be placed in a file that changes as a whole.
    long[0] ^= 0xff;
    fs::write(dir.path().join("long.bin"), &long).unwrap();
    let guarded = wheat(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &third,
            "--guard",
            "long.bin:0:1",
            "long.bin",
        ],
    );
    assert!(!guarded.status.success());
    let stderr = String::from_utf8_lossy(&guarded.stderr);
    assert!(stderr.contains("changes as a whole"), "{stderr}");

    // Shrinking it under the bound is a whole-file edit too.
    fs::write(dir.path().join("long.bin"), b"short now\n").unwrap();
    let fourth = add(&dir, &change, &third, "long.bin");
    let edits = shown_edits(&dir, &fourth);
    assert!(edits.contains("exact-file"), "{edits}");
}

const OBSERVED_PATH: &str = "observed.bin";
const OBSERVED_LENGTH: usize = 18 << 20;

/// Populate the packed store independently of workspace capture. No tree or
/// edit refers to this manifest before the tested add.
fn observed_long_file() -> (Sandbox, String, String, ContentId) {
    let (dir, change, predecessor) = setup();
    ok(dir.path(), &["materialize"]);
    let bytes = noise(7, OBSERVED_LENGTH);
    fs::write(dir.path().join(OBSERVED_PATH), &bytes).unwrap();
    let objects = PackedObjectStore::open(store_path(dir.path()).join("storage")).unwrap();
    let content = objects.content_store();
    let id = ContentId::of(&bytes);
    assert_eq!(content.put(&bytes).unwrap(), id);
    assert!(content.chunk_manifest(id).unwrap().is_some());
    content.verify(id).unwrap();
    drop(content);
    objects.close().unwrap();
    (dir, change, predecessor, id)
}

#[derive(Debug, PartialEq, Eq)]
struct AddPublication {
    head: Vec<u8>,
    metadata: WorkspaceMetadata,
    pin: WorkspacePin,
}

fn add_publication(dir: &Sandbox) -> AddPublication {
    let head = fs::read(store_path(dir.path()).join("repository.head")).unwrap();
    let metadata = WorkspaceMetadata::read(dir.path()).unwrap();
    // Do not run another CLI command before checking: reconciliation could
    // obscure an unintended change to the durable pin.
    let pin = WorkspaceRegistry::new(&metadata.store.path, metadata.store.store_id)
        .unwrap()
        .read(metadata.workspace_id)
        .unwrap();
    AddPublication {
        head,
        metadata,
        pin,
    }
}

fn assert_observed_add_refused(dir: &Sandbox, change: &str, predecessor: &str) {
    let before = add_publication(dir);
    assert_eq!(
        before.pin.stable.materialized.unwrap().view,
        before.metadata.effective_view()
    );
    assert!(before.metadata.pending_repository_operation.is_none());
    assert!(before.pin.pending_repository_cas.is_none());
    assert!(before.pin.pending_materialization.is_none());
    let output = wheat(
        dir.path(),
        &[
            "add",
            "--change",
            change,
            "--predecessor",
            predecessor,
            OBSERVED_PATH,
        ],
    );
    let after = add_publication(dir);
    let head_unchanged = after.head == before.head;
    let selection_unchanged = after.metadata == before.metadata;
    let pin_unchanged = after.pin == before.pin;
    assert!(
        matches!(output.status.code(), Some(code) if code != 0)
            && head_unchanged
            && selection_unchanged
            && pin_unchanged,
        "add must refuse before publication: head unchanged={head_unchanged}, \
         selection unchanged={selection_unchanged}, pin unchanged={pin_unchanged}; {output:?}"
    );
}

#[test]
fn add_refuses_an_observed_manifest_with_the_wrong_logical_content() {
    let (dir, change, predecessor, id) = observed_long_file();
    let objects = PackedObjectStore::open(store_path(dir.path()).join("storage")).unwrap();
    let content = objects.content_store();
    let mut manifest = content.chunk_manifest(id).unwrap().unwrap();
    let ContentManifestEntries::Chunks(chunks) = &mut manifest.entries else {
        panic!("expected direct chunk references");
    };
    // All referenced chunks are intact. Rearranging the first two changes the
    // reconstructed bytes without changing the canonical payload size or header.
    assert_ne!(chunks[0].id, chunks[1].id);
    chunks.swap(0, 1);
    let payload = encode_content_chunk_manifest(&manifest).unwrap();
    let path = content.path(id);
    let mut envelope = fs::read(&path).unwrap();
    envelope[CONTENT_ENVELOPE_HEADER_ENCODED_SIZE..].copy_from_slice(&payload);
    fs::write(path, envelope).unwrap();
    assert_eq!(content.logical_length(id).unwrap(), OBSERVED_LENGTH as u64);
    assert_eq!(content.chunk_manifest(id).unwrap(), Some(manifest));
    assert!(matches!(
        content.verify(id),
        Err(ContentStoreError::Corrupt { expected, .. }) if expected == id
    ));
    drop(content);
    objects.close().unwrap();

    assert_observed_add_refused(&dir, &change, &predecessor);
}

#[test]
fn add_refuses_an_observed_manifest_with_a_missing_chunk() {
    let (dir, change, predecessor, id) = observed_long_file();
    let objects = PackedObjectStore::open(store_path(dir.path()).join("storage")).unwrap();
    let content = objects.content_store();
    let manifest = content.chunk_manifest(id).unwrap().unwrap();
    let ContentManifestEntries::Chunks(chunks) = &manifest.entries else {
        panic!("expected direct chunk references");
    };
    let missing = chunks[0].id;
    fs::remove_file(content.path(missing)).unwrap();
    assert_eq!(content.chunk_manifest(id).unwrap(), Some(manifest));
    assert!(matches!(
        content.verify(id),
        Err(ContentStoreError::Missing(chunk)) if chunk == missing
    ));
    drop(content);
    objects.close().unwrap();

    assert_observed_add_refused(&dir, &change, &predecessor);
}

#[tokio::test]
async fn add_accepts_an_observed_manifest_with_a_valid_closure() {
    let (dir, change, predecessor, id) = observed_long_file();
    let before = add_publication(&dir);
    let revision = add(&dir, &change, &predecessor, OBSERVED_PATH);
    let after = add_publication(&dir);
    assert_ne!(revision, predecessor);
    assert_ne!(after.head, before.head);
    assert_ne!(
        after.metadata.effective_view(),
        before.metadata.effective_view()
    );
    assert_eq!(
        after.pin.stable.materialized.unwrap().view,
        after.metadata.effective_view()
    );
    let pinned_tree = after.pin.stable.materialized.unwrap().tree;
    let objects = PackedObjectStore::open(store_path(dir.path()).join("storage")).unwrap();
    let captured = MerkleTreeStore::new(&objects)
        .lookup(pinned_tree, &[OBSERVED_PATH.to_owned()])
        .await
        .unwrap()
        .expect("add pinned the captured file");
    assert_eq!(captured.content, id);
    objects.content_store().verify(captured.content).unwrap();
    objects.close().unwrap();
}

#[test]
fn a_file_over_the_file_limit_is_refused_until_wheat_json_raises_it() {
    let (dir, change, first) = setup();
    let refused = |path: &str| {
        let output = wheat(
            dir.path(),
            &["add", "--change", &change, "--predecessor", &first, path],
        );
        assert_eq!(output.status.code(), Some(5), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            stderr.contains("file limit") && stderr.contains(".wheat.json"),
            "{stderr}"
        );
    };
    // The default is 256 MiB. A sparse file reads fast.
    let sparse = fs::File::create(dir.path().join("sparse.bin")).unwrap();
    sparse.set_len((256 << 20) + 1).unwrap();
    refused("sparse.bin");

    // `.wheat.json` sets the limit in either direction, as it is on disk.
    fs::write(dir.path().join("long.bin"), noise(2, 18 << 20)).unwrap();
    fs::write(
        dir.path().join(".wheat.json"),
        r#"{"format":"wheat-repository","version":1,"max_file_bytes":17825792}"#,
    )
    .unwrap();
    refused("long.bin");
    fs::write(
        dir.path().join(".wheat.json"),
        r#"{"format":"wheat-repository","version":1,"max_file_bytes":20971520}"#,
    )
    .unwrap();
    let added = add(&dir, &change, &first, "long.bin");
    assert!(shown_edits(&dir, &added).contains("exact-file"));

    // A malformed `.wheat.json` stops add rather than falling back to the default.
    fs::write(dir.path().join(".wheat.json"), "{}").unwrap();
    let output = wheat(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &added,
            "long.bin",
        ],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(".wheat.json: "), "{stderr}");
}

#[test]
fn long_text_is_added_with_the_line_endings_status_sees() {
    let (dir, change, first) = setup();
    let crlf = "a line of text\r\n".repeat(20 << 16);
    assert!(crlf.len() > 16 << 20);
    fs::write(dir.path().join("long.txt"), &crlf).unwrap();
    fs::write(dir.path().join("short.txt"), "a line of text\r\n").unwrap();
    let added = ok(
        dir.path(),
        &[
            "add",
            "--change",
            &change,
            "--predecessor",
            &first,
            "long.txt",
            "short.txt",
        ],
    );
    // Both are stored with LF line endings, so both now differ from their workspace
    // bytes in the same way.
    let stdout = String::from_utf8_lossy(&added.stdout);
    assert!(stdout.contains("diverged long.txt"), "{stdout}");
    assert!(stdout.contains("diverged short.txt"), "{stdout}");
}
