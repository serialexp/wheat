//! Checkout barrier/recovery contracts. Process exits and injected returned
//! errors model software cuts, not physical persistence after power loss.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    collections::BTreeSet,
    fs,
    os::unix::{
        fs::{MetadataExt, PermissionsExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Output},
};

use wheat_client::{
    workspace_metadata::WorkspaceMetadata,
    workspace_registry::{WorkspacePin, WorkspaceRegistry},
};
use wheat_core::MATERIALIZATION_PROGRESS_RECORD_ENCODED_SIZE;

use crate::materialization_recovery::{git, source_with_delta, wheat, wheat_command};

const STAGE_SEAL: &str = "client.materialization.stage-seal";
const INSTALL_SEAL: &str = "client.materialization.install-seal";
const PROGRESS_RESYNC: &str = "client.materialization.progress-resync";
const PROGRESS_APPEND: &str = "client.materialization.progress-append";

/// More directories than a phase keeps open, in one batch.
const TREES: usize = 80;

fn tree(i: usize) -> String {
    format!("tree-{i:03}")
}

fn stop_at(command: &mut Command, checkpoint: &str) -> Output {
    command
        .env("WHEAT_TEST_MATERIALIZATION_FAIL_AFTER", checkpoint)
        .env("WHEAT_TEST_MATERIALIZATION_FAIL_MODE", "exit")
        .output()
        .unwrap()
}

fn assert_success(output: Output) {
    assert!(output.status.success(), "{output:?}");
}

fn identity(path: &Path) -> (u64, u64) {
    let metadata = fs::symlink_metadata(path).unwrap();
    (metadata.dev(), metadata.ino())
}

#[derive(Debug, PartialEq, Eq)]
struct FileEvidence {
    identity: (u64, u64),
    bytes: Vec<u8>,
}

impl FileEvidence {
    fn read(path: &Path) -> Self {
        Self {
            identity: identity(path),
            bytes: fs::read(path).unwrap(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct TransactionEvidence {
    journal: FileEvidence,
    progress: FileEvidence,
    metadata: FileEvidence,
    pin: WorkspacePin,
}

struct Checkout {
    trees: usize,
    fixture: tempfile::TempDir,
    workspace: PathBuf,
    transaction: PathBuf,
}

impl Checkout {
    fn interrupted_at(checkpoint: &str) -> Self {
        Self::start(0, checkpoint, None)
    }

    /// Stops a checkout that also creates `TREES` files, each two directories deep.
    fn wide_interrupted_at(checkpoint: &str) -> Self {
        Self::start(TREES, checkpoint, None)
    }

    fn start(trees: usize, checkpoint: &str, trace: Option<&Path>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let stores = root.path().join("stores");
        let source = source_with_delta(root.path());
        if trees != 0 {
            git(&source, &["checkout", "feature"]);
            for i in 0..trees {
                let parent = source.join(tree(i)).join("inner");
                fs::create_dir_all(&parent).unwrap();
                fs::write(parent.join("leaf"), format!("leaf {i}\n")).unwrap();
            }
            git(&source, &["add", "."]);
            git(&source, &["commit", "-m", "trees"]);
            git(&source, &["checkout", "main"]);
        }
        let workspace = root.path().join("workspace");
        let path = workspace.to_str().unwrap();
        assert_success(wheat(
            &stores,
            &[
                "import",
                source.to_str().unwrap(),
                path,
                "--branch",
                "refs/heads/main",
            ],
            None,
        ));
        fs::write(workspace.join("unrelated"), b"user data\n").unwrap();
        let mut switch = wheat_command(&stores, &["--workspace", path, "switch", "feature"]);
        if let Some(trace) = trace {
            switch.env("WHEAT_PUBLICATION_TEST_TRACE_DIR", trace);
        }
        let stopped = stop_at(&mut switch, checkpoint);
        assert_eq!(stopped.status.code(), Some(86), "{stopped:?}");
        let mut entries =
            fs::read_dir(workspace.join(".wheat/materialization-transactions")).unwrap();
        let transaction = entries.next().unwrap().unwrap().path();
        assert_eq!(entries.count(), 0);
        Self {
            trees,
            fixture: root,
            workspace,
            transaction,
        }
    }

    fn status_command(&self) -> Command {
        wheat_command(
            &self.fixture.path().join("stores"),
            &["--workspace", self.workspace.to_str().unwrap(), "status"],
        )
    }

    fn recover(&self) -> Output {
        self.status_command().output().unwrap()
    }

    fn interrupt_recovery(&self, checkpoint: &str) -> Output {
        stop_at(&mut self.status_command(), checkpoint)
    }

    fn trees(&self) -> Vec<PathBuf> {
        (0..self.trees)
            .map(|i| self.workspace.join(tree(i)))
            .collect()
    }

    /// Checks the syncs that staging a wide checkout owes, all of them before the seal
    /// that lets progress name the batch. `files` are the staged files it has to sync.
    fn assert_stage_synced(&self, trace: &Path, files: &BTreeSet<(u64, u64)>) {
        let text = read_trace(trace);
        let events = read_events(&text);
        let position = |site: &str, phase: &str| {
            events
                .iter()
                .position(|event| event.site == site && event.phase == phase)
                .unwrap_or_else(|| panic!("no {phase} of {site}"))
        };
        let seal = position(STAGE_SEAL, "device-barrier-start");
        let stage: Vec<_> = events[..seal]
            .iter()
            .filter(|event| event.site == STAGE_SEAL)
            .collect();
        let synced = |phase: &str| -> Vec<_> {
            stage
                .iter()
                .filter(|event| event.phase == phase)
                .map(|event| event.synced)
                .collect()
        };

        // The root is synced twice: the links are more than the cached handles, so
        // some are made after its first sync. Each tree holds one link.
        let root = identity(&self.workspace);
        let transaction = identity(&self.transaction);
        let mut expected = vec![root, root, transaction];
        expected.extend(self.trees().iter().map(|tree| identity(tree)));
        expected.sort_unstable();
        let mut directories = synced("directory-synced");
        directories.sort_unstable();
        assert_eq!(directories, expected);

        // The staged names are renamed into place first. On Linux only this sync makes
        // them durable, since `syncfs` precedes the renames.
        let last = stage.last().unwrap();
        assert_eq!(
            (last.phase, last.synced),
            ("directory-synced", transaction),
            "the transaction directory is synced last"
        );

        let file_syncs = synced("file-synced");
        assert_eq!(file_syncs.len(), files.len(), "no file is synced twice");
        assert_eq!(&file_syncs.into_iter().collect::<BTreeSet<_>>(), files);
    }

    /// Every regular file staged for the wide checkout, tombstone included.
    fn staged_files(&self) -> BTreeSet<(u64, u64)> {
        let files: BTreeSet<_> = self.plan()["installs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|install| identity(&self.transaction.join(install["staged"].as_str().unwrap())))
            .collect();
        assert_eq!(files.len(), TREES + 3);
        files
    }

    fn failed_barrier(&self, site: &str, errno: i32, witness: (u64, u64)) {
        let trace = tempfile::tempdir_in(self.fixture.path()).unwrap();
        let output = self
            .status_command()
            .env(
                "WHEAT_PUBLICATION_TEST_TRACE_DIR",
                trace.path().canonicalize().unwrap(),
            )
            .env("WHEAT_PUBLICATION_TEST_FAIL_BARRIER", site)
            .env("WHEAT_PUBLICATION_TEST_FAIL_ERRNO", errno.to_string())
            .output()
            .unwrap();
        let text = read_trace(trace.path());
        let events = read_events(&text);
        let attempts: Vec<_> = events.iter().filter(|event| event.site == site).collect();
        assert_eq!(
            attempts
                .iter()
                .map(|event| event.phase)
                .filter(|phase| {
                    matches!(
                        *phase,
                        "device-barrier-start" | "F_FULLFSYNC" | "finished" | "acknowledgement"
                    )
                })
                .collect::<Vec<_>>(),
            ["device-barrier-start"],
            "{site}: {output:?}"
        );
        assert!(attempts.iter().all(|event| event.witness == witness));
        assert!(!output.status.success(), "{output:?}");
        let error = std::io::Error::from_raw_os_error(errno).to_string();
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(&error),
            "{output:?}"
        );
    }

    fn pin(&self, metadata: &WorkspaceMetadata) -> WorkspacePin {
        WorkspaceRegistry::new(&metadata.store.path, metadata.store.store_id)
            .unwrap()
            .read(metadata.workspace_id)
            .unwrap()
    }

    fn evidence(&self) -> TransactionEvidence {
        TransactionEvidence {
            journal: FileEvidence::read(&self.workspace.join(".wheat/materialization.json")),
            progress: FileEvidence::read(&self.transaction.join("progress.log")),
            metadata: FileEvidence::read(&self.workspace.join(".wheat/workspace.meta")),
            pin: self.pin(&WorkspaceMetadata::read(&self.workspace).unwrap()),
        }
    }

    fn plan(&self) -> serde_json::Value {
        serde_json::from_slice(
            &fs::read(self.workspace.join(".wheat/materialization.json")).unwrap(),
        )
        .unwrap()
    }

    fn staged_slot(&self, path: &str, value: &[u8]) -> PathBuf {
        let plan = self.plan();
        let installs = plan["installs"].as_array().unwrap();
        let mut entries = installs.iter().filter(|install| install["path"] == path);
        let entry = entries.next().unwrap();
        assert!(entries.next().is_none());
        let slot = self.transaction.join(entry["staged"].as_str().unwrap());
        assert_eq!(fs::read(&slot).unwrap(), value);
        slot
    }

    fn first_staged_slot(&self) -> PathBuf {
        let plan = self.plan();
        let name = plan["installs"][0]["staged"].as_str().unwrap();
        let slot = self.transaction.join(name);
        assert!(slot.is_file());
        slot
    }

    fn assert_uninstalled(&self) {
        assert!(!self.workspace.join("create").exists());
        for tree in self.trees() {
            assert!(!tree.join("inner/leaf").exists());
        }
        assert_eq!(fs::read(self.workspace.join("replace")).unwrap(), b"old\n");
        assert_eq!(
            fs::read(self.workspace.join("delete")).unwrap(),
            b"delete\n"
        );
        assert_eq!(
            fs::read(self.workspace.join("unrelated")).unwrap(),
            b"user data\n"
        );
    }

    fn assert_finished(&self) {
        assert_eq!(
            fs::read(self.workspace.join("create")).unwrap(),
            b"create\n"
        );
        assert_eq!(fs::read(self.workspace.join("replace")).unwrap(), b"new\n");
        assert!(!self.workspace.join("delete").exists());
        for (i, tree) in self.trees().iter().enumerate() {
            assert_eq!(
                fs::read_to_string(tree.join("inner/leaf")).unwrap(),
                format!("leaf {i}\n")
            );
        }
        assert_eq!(
            fs::read(self.workspace.join("unrelated")).unwrap(),
            b"user data\n"
        );
        assert!(!self.workspace.join(".wheat/materialization.json").exists());
        assert!(!self.transaction.exists());
        let metadata = WorkspaceMetadata::read(&self.workspace).unwrap();
        assert_eq!(metadata.active_label.as_deref(), Some("feature"));
        let pin = self.pin(&metadata);
        assert!(pin.pending_materialization.is_none());
        assert_eq!(
            pin.stable.materialized.unwrap().view,
            metadata.materialized.unwrap().view
        );
    }
}

/// A checkout decides whether a file is executable, not who else may read it.
#[test]
fn checked_out_files_keep_a_private_umask() {
    let root = tempfile::tempdir().unwrap();
    let stores = root.path().join("stores");
    let source = source_with_delta(root.path());
    let tool = source.join("tool");
    git(&source, &["checkout", "feature"]);
    fs::write(&tool, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    git(&source, &["add", "tool"]);
    git(&source, &["commit", "-m", "tool"]);
    git(&source, &["checkout", "main"]);

    let workspace = root.path().join("workspace");
    let path = workspace.to_str().unwrap();
    let source = source.to_str().unwrap();
    for args in [
        &["import", source, path, "--branch", "refs/heads/main"][..],
        &["--workspace", path, "switch", "feature"],
    ] {
        let mut command = wheat_command(&stores, args);
        // SAFETY: umask is async-signal-safe and the closure doesn't allocate.
        unsafe {
            command.pre_exec(|| {
                libc::umask(0o077);
                Ok(())
            });
        }
        assert_success(command.output().unwrap());
    }
    // `same` was written by the import, the rest by the switch.
    for (name, mode) in [
        ("same", 0o600),
        ("create", 0o600),
        ("replace", 0o600),
        ("tool", 0o700),
    ] {
        let found = fs::metadata(workspace.join(name)).unwrap().mode() & 0o777;
        assert_eq!(found, mode, "{name} has mode {found:o}");
    }
}

#[test]
fn authenticated_unrecorded_torn_replacement_is_rebuilt() {
    let checkout = Checkout::interrupted_at("staged");
    let slot = checkout.staged_slot("replace", b"new\n");
    let evidence = checkout.evidence();
    assert!(evidence.progress.bytes.is_empty());
    assert!(evidence.pin.pending_materialization.is_some());
    checkout.assert_uninstalled();

    // Emulate the *named* inode with incomplete contents, not the easier
    // `writing-leaf-*` case whose contents were never eligible for install.
    fs::OpenOptions::new()
        .write(true)
        .open(slot)
        .unwrap()
        .set_len(2)
        .unwrap();
    assert_success(checkout.recover());
    checkout.assert_finished();
}

#[test]
fn recorded_torn_replacement_never_becomes_discardable() {
    let checkout = Checkout::interrupted_at("intent-persisted");
    let slot = checkout.staged_slot("replace", b"new\n");
    // Equal width also exercises content authentication, not only a length check.
    fs::write(&slot, b"bad\n").unwrap();
    let staged = FileEvidence::read(&slot);
    let evidence = checkout.evidence();
    assert_eq!(
        evidence.progress.bytes.len(),
        MATERIALIZATION_PROGRESS_RECORD_ENCODED_SIZE
    );

    assert!(!checkout.recover().status.success());
    assert_eq!(FileEvidence::read(&slot), staged);
    assert_eq!(checkout.evidence(), evidence);
    // Replay may settle an earlier intent, but not overwrite the replacement
    // whose staged bytes failed authentication.
    assert_eq!(
        fs::read(checkout.workspace.join("replace")).unwrap(),
        b"old\n"
    );
    assert_eq!(
        fs::read(checkout.workspace.join("unrelated")).unwrap(),
        b"user data\n"
    );
}

#[test]
fn unrecorded_torn_leaf_with_an_extra_link_is_preserved() {
    let checkout = Checkout::interrupted_at("staged");
    // Corrupt the first operation, so no independent prepared prefix can run.
    let slot = checkout.first_staged_slot();
    fs::write(&slot, b"bad\n").unwrap();
    let outsider = checkout.workspace.join("outside-hardlink");
    fs::hard_link(&slot, &outsider).unwrap();
    let staged = FileEvidence::read(&slot);
    let evidence = checkout.evidence();
    assert!(evidence.progress.bytes.is_empty());

    assert!(!checkout.recover().status.success());
    assert_eq!(FileEvidence::read(&slot), staged);
    assert_eq!(FileEvidence::read(&outsider), staged);
    assert_eq!(fs::symlink_metadata(&slot).unwrap().nlink(), 2);
    checkout.assert_uninstalled();
    assert_eq!(checkout.evidence(), evidence);
}

#[test]
fn unrecorded_wrong_type_is_not_unlinked_and_its_target_is_not_followed() {
    let checkout = Checkout::interrupted_at("staged");
    // Corrupt the first operation, so no independent prepared prefix can run.
    let slot = checkout.first_staged_slot();
    fs::remove_file(&slot).unwrap();
    let outsider = checkout.workspace.join("unrelated");
    symlink(&outsider, &slot).unwrap();
    let staged_identity = identity(&slot);
    let evidence = checkout.evidence();
    assert!(evidence.progress.bytes.is_empty());

    assert!(!checkout.recover().status.success());
    assert_eq!(identity(&slot), staged_identity);
    assert_eq!(fs::read_link(&slot).unwrap(), outsider);
    assert_eq!(fs::read(&outsider).unwrap(), b"user data\n");
    checkout.assert_uninstalled();
    assert_eq!(checkout.evidence(), evidence);
}

#[test]
fn unrecorded_torn_replacement_does_not_override_a_new_live_preimage() {
    let checkout = Checkout::interrupted_at("staged");
    let slot = checkout.staged_slot("replace", b"new\n");
    fs::write(&slot, b"bad\n").unwrap();
    let live = checkout.workspace.join("replace");
    fs::write(&live, b"edited since checkout\n").unwrap();
    let staged = FileEvidence::read(&slot);
    let live_before = FileEvidence::read(&live);
    let evidence = checkout.evidence();
    assert!(evidence.progress.bytes.is_empty());

    assert!(!checkout.recover().status.success());
    assert_eq!(FileEvidence::read(&slot), staged);
    assert_eq!(FileEvidence::read(&live), live_before);
    assert_eq!(
        fs::read(checkout.workspace.join("delete")).unwrap(),
        b"delete\n"
    );
    assert!(!checkout.workspace.join("create").exists());
    assert_eq!(checkout.evidence(), evidence);
}

#[test]
fn stage_seal_enospc_preserves_progress_and_live_preimages() {
    let checkout = Checkout::interrupted_at("staged");
    let slot = checkout.staged_slot("replace", b"new\n");
    let staged = FileEvidence::read(&slot);
    let evidence = checkout.evidence();
    assert!(evidence.progress.bytes.is_empty());

    checkout.failed_barrier(STAGE_SEAL, libc::ENOSPC, evidence.progress.identity);
    checkout.assert_uninstalled();
    assert_eq!(checkout.evidence(), evidence);
    assert_eq!(FileEvidence::read(&slot), staged);
    assert_success(checkout.recover());
    checkout.assert_finished();
}

#[test]
fn progress_flush_failure_leaves_visible_intent_without_install_authority() {
    let checkout = Checkout::interrupted_at("staged");
    let slot = checkout.staged_slot("replace", b"new\n");
    let staged = FileEvidence::read(&slot);
    let before = checkout.evidence();
    assert!(before.progress.bytes.is_empty());

    checkout.failed_barrier(PROGRESS_APPEND, libc::ENOSPC, before.progress.identity);
    checkout.assert_uninstalled();
    assert_eq!(FileEvidence::read(&slot), staged);
    let after = checkout.evidence();
    assert_eq!(after.journal, before.journal);
    assert_eq!(after.metadata, before.metadata);
    assert_eq!(after.pin, before.pin);
    assert_eq!(after.progress.identity, before.progress.identity);
    assert_eq!(
        after.progress.bytes.len(),
        MATERIALIZATION_PROGRESS_RECORD_ENCODED_SIZE
    );

    // Retry of a completely visible but unacknowledged append must run the
    // checked progress fence before it can replay any of the installs.
    checkout.failed_barrier(PROGRESS_RESYNC, libc::EIO, after.progress.identity);
    checkout.assert_uninstalled();
    assert_eq!(checkout.evidence(), after);
    assert_eq!(FileEvidence::read(&slot), staged);
    assert_success(checkout.recover());
    checkout.assert_finished();
}

/// Nothing after an unsealed batch may rely on it: the installs are visible, but the
/// target isn't published and the evidence to replay them stays.
#[test]
fn install_seal_failure_publishes_nothing_and_keeps_the_evidence() {
    let checkout = Checkout::interrupted_at("staged");
    let before = checkout.evidence();

    checkout.failed_barrier(INSTALL_SEAL, libc::ENOSPC, before.progress.identity);
    let after = checkout.evidence();
    assert_eq!(after.journal, before.journal);
    assert_eq!(after.metadata, before.metadata);
    assert_eq!(after.pin, before.pin);
    assert_eq!(after.progress.identity, before.progress.identity);
    assert_eq!(
        after.progress.bytes.len(),
        MATERIALIZATION_PROGRESS_RECORD_ENCODED_SIZE
    );

    // The replay of the recorded batch has to reach the same seal.
    checkout.failed_barrier(INSTALL_SEAL, libc::EIO, before.progress.identity);
    assert_eq!(checkout.evidence(), after);
    assert_success(checkout.recover());
    checkout.assert_finished();
}

#[test]
fn a_stage_syncs_every_link_and_file_before_its_seal() {
    let trace = tempfile::tempdir().unwrap();
    let path = trace.path().canonicalize().unwrap();
    let checkout = Checkout::start(TREES, "stage-sealed", Some(&path));
    // Linux submits the new files with one `syncfs`, which this trace doesn't show.
    let files = if cfg!(target_os = "macos") {
        checkout.staged_files()
    } else {
        BTreeSet::new()
    };
    checkout.assert_stage_synced(&path, &files);
}

/// Both ends of every install's rename are synced before the seal that lets the
/// evidence for replaying it go.
#[test]
fn an_install_syncs_every_parent_and_the_transaction_before_its_seal() {
    let trace = tempfile::tempdir().unwrap();
    let path = trace.path().canonicalize().unwrap();
    let checkout = Checkout::start(TREES, "batch-synced", Some(&path));
    let text = read_trace(&path);
    let events = read_events(&text);
    let install: Vec<_> = events
        .iter()
        .filter(|event| event.site == INSTALL_SEAL)
        .take_while(|event| event.phase != "device-barrier-start")
        .collect();
    let last_rename = install
        .iter()
        .rposition(|event| event.phase == "mutation")
        .unwrap();
    let last = install.last().unwrap();
    assert!(last_rename < install.len() - 1);
    assert_eq!(
        (last.phase, last.synced),
        ("directory-synced", identity(&checkout.transaction)),
        "the transaction directory is synced last"
    );
    let synced: BTreeSet<_> = install
        .iter()
        .filter(|event| event.phase == "directory-synced")
        .map(|event| event.synced)
        .collect();
    for tree in checkout.trees() {
        assert!(synced.contains(&identity(&tree.join("inner"))), "{tree:?}");
    }
    assert_success(checkout.recover());
    checkout.assert_finished();
}

/// A recovery can't know which syncs the interrupted run made, so it makes them all,
/// for the staged files it adopts and the directories it finds.
#[test]
fn a_recovered_stage_syncs_every_adopted_file_and_existing_link_before_its_seal() {
    let checkout = Checkout::wide_interrupted_at("staged");
    let files = checkout.staged_files();
    let trace = tempfile::tempdir().unwrap();
    let path = trace.path().canonicalize().unwrap();
    let mut recovery = checkout.status_command();
    recovery.env("WHEAT_PUBLICATION_TEST_TRACE_DIR", &path);
    let stopped = stop_at(&mut recovery, "stage-sealed");
    assert_eq!(stopped.status.code(), Some(86), "{stopped:?}");
    assert_eq!(checkout.staged_files(), files);
    checkout.assert_stage_synced(&path, &files);
    assert_success(checkout.recover());
    checkout.assert_finished();
}

/// Stops at every step of staging, recording and sealing a batch, then stops the
/// recovery at the same step before letting it finish.
#[test]
fn an_interruption_at_every_step_of_a_batch_recovers() {
    // Linux syncs the staged files together, so it has no step for each of them.
    let leaf_syncs: &[&str] = if cfg!(target_os = "macos") {
        &["before-staged-leaf-sync", "staged-leaf-synced"]
    } else {
        &[]
    };
    let before_intent = [
        "before-scaffolding-directory-sync",
        "before-stage-rename",
        "stage-renamed",
        "before-stage-directory-sync",
        "stage-sealed",
        "before-progress-write",
        "progress-written",
    ];
    for checkpoint in leaf_syncs.iter().copied().chain(before_intent) {
        let checkout = Checkout::wide_interrupted_at(checkpoint);
        checkout.assert_uninstalled();
        // A complete record is an intent, so its recovery replays and stages nothing.
        if checkpoint != "progress-written" {
            assert_eq!(
                checkout.interrupt_recovery(checkpoint).status.code(),
                Some(86),
                "{checkpoint}"
            );
            checkout.assert_uninstalled();
        }
        assert_success(checkout.recover());
        checkout.assert_finished();
    }

    // Only a recovery finds staged files to adopt.
    for checkpoint in ["before-adopted-leaf-sync", "adopted-leaf-synced"] {
        let checkout = Checkout::wide_interrupted_at("staged");
        for _ in 0..2 {
            let stopped = checkout.interrupt_recovery(checkpoint);
            assert_eq!(stopped.status.code(), Some(86), "{checkpoint}");
            checkout.assert_uninstalled();
        }
        assert_success(checkout.recover());
        checkout.assert_finished();
    }

    let checkout = Checkout::interrupted_at("before-install-seal");
    let evidence = checkout.evidence();
    assert_eq!(
        checkout
            .interrupt_recovery("before-install-seal")
            .status
            .code(),
        Some(86)
    );
    assert_eq!(checkout.evidence(), evidence);
    assert_success(checkout.recover());
    checkout.assert_finished();
}

#[test]
fn complete_visible_intent_is_resynced_on_held_progress_before_replay() {
    let checkout = Checkout::interrupted_at("intent-persisted");
    let evidence = checkout.evidence();
    assert_eq!(
        evidence.progress.bytes.len(),
        MATERIALIZATION_PROGRESS_RECORD_ENCODED_SIZE
    );
    checkout.assert_uninstalled();

    let trace = tempfile::tempdir_in(checkout.fixture.path()).unwrap();
    let output = checkout
        .status_command()
        .env(
            "WHEAT_PUBLICATION_TEST_TRACE_DIR",
            trace.path().canonicalize().unwrap(),
        )
        .env("WHEAT_TEST_MATERIALIZATION_FAIL_AFTER", "installed")
        .env("WHEAT_TEST_MATERIALIZATION_FAIL_MODE", "exit")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(86), "{output:?}");
    let text = read_trace(trace.path());
    let events = read_events(&text);
    let attempts: Vec<_> = events
        .iter()
        .filter(|event| event.site == PROGRESS_RESYNC)
        .collect();
    assert_eq!(
        attempts
            .iter()
            .filter(|event| event.phase == "device-barrier-start")
            .count(),
        1,
        "dispatch and replay must not resync the same complete prefix twice: {attempts:?}"
    );
    assert_eq!(
        attempts
            .iter()
            .filter(|event| event.phase == "finished")
            .count(),
        1,
        "{attempts:?}"
    );
    assert!(
        attempts
            .iter()
            .all(|event| event.witness == evidence.progress.identity)
    );
    #[cfg(target_os = "macos")]
    assert_eq!(
        attempts
            .iter()
            .filter(|event| event.phase == "F_FULLFSYNC")
            .count(),
        1,
        "{attempts:?}"
    );
    assert_eq!(checkout.evidence(), evidence);
    assert_success(checkout.recover());
    checkout.assert_finished();
}

fn read_trace(directory: &Path) -> String {
    let mut traces = fs::read_dir(directory).unwrap();
    let path = traces
        .next()
        .expect("expected a publication audit file")
        .unwrap()
        .path();
    assert_eq!(traces.count(), 0);
    fs::read_to_string(path).unwrap()
}

#[derive(Debug)]
struct Event<'a> {
    site: &'a str,
    phase: &'a str,
    witness: (u64, u64),
    synced: (u64, u64),
}

fn read_events(text: &str) -> Vec<Event<'_>> {
    text.lines()
        .map(|line| {
            let fields: Vec<_> = line.split('\t').collect();
            assert_eq!(fields.len(), 7, "{line:?}");
            let number = |i: usize| fields[i].parse::<u64>().unwrap();
            Event {
                site: fields[1],
                phase: fields[2],
                witness: (number(3), number(4)),
                synced: (number(5), number(6)),
            }
        })
        .collect()
}

#[cfg(target_os = "macos")]
mod native {
    use std::io;

    use super::*;

    const FILES: usize = 80; // one batch, more distinct parents than the cache ceiling

    fn wide_checkout(soft_limit: libc::rlim_t) {
        let root = tempfile::tempdir().unwrap();
        let stores = root.path().join("stores");
        let source = root.path().join("source");
        let workspace = root.path().join("workspace");
        let trace = root.path().canonicalize().unwrap().join("evidence");
        fs::create_dir(&trace).unwrap();
        let path = workspace.to_str().unwrap();
        git(
            root.path(),
            &["init", "-b", "main", source.to_str().unwrap()],
        );
        let parents: Vec<_> = (0..FILES).map(|i| format!("parent-{i:03}")).collect();
        for parent in &parents {
            fs::create_dir(source.join(parent)).unwrap();
            fs::write(source.join(parent).join("leaf"), b"old\n").unwrap();
        }
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "main"]);
        git(&source, &["checkout", "-b", "feature"]);
        for parent in &parents {
            fs::write(source.join(parent).join("leaf"), b"new\n").unwrap();
        }
        git(&source, &["commit", "-am", "feature"]);
        git(&source, &["checkout", "main"]);
        git(&source, &["commit", "--allow-empty", "-m", "main frontier"]);
        assert_success(wheat(
            &stores,
            &[
                "import",
                source.to_str().unwrap(),
                path,
                "--branch",
                "refs/heads/main",
            ],
            None,
        ));

        let mut command = wheat_command(&stores, &["--workspace", path, "switch", "feature"]);
        command
            .env("WHEAT_PUBLICATION_TEST_TRACE_DIR", &trace)
            .env("WHEAT_TEST_MATERIALIZATION_FAIL_AFTER", "all-installed")
            .env("WHEAT_TEST_MATERIALIZATION_FAIL_MODE", "exit");
        // Only the checkout subprocess is constrained; fixture creation must not
        // influence the descriptor-pressure result. pre_exec uses only syscalls.
        unsafe {
            command.pre_exec(move || {
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
                limit.rlim_cur = soft_limit;
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = command.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(86),
            "soft fd limit {soft_limit}: {output:?}"
        );

        let transaction = fs::read_dir(workspace.join(".wheat/materialization-transactions"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let progress = transaction.join("progress.log");
        assert_eq!(
            fs::read(&progress).unwrap().len(),
            MATERIALIZATION_PROGRESS_RECORD_ENCODED_SIZE
        );
        let progress_identity = identity(&progress);
        let leaves = parents
            .iter()
            .map(|parent| {
                let path = workspace.join(parent).join("leaf");
                assert_eq!(fs::read(&path).unwrap(), b"new\n");
                identity(&path)
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(leaves.len(), FILES);

        let text = read_trace(&trace);
        let events = read_events(&text);
        // Exactly the three batch fences on the progress inode. The cut excludes
        // completion and retirement; unrelated publication sites may still flush.
        let fences: Vec<_> = events
            .iter()
            .enumerate()
            .filter_map(|(i, event)| {
                (event.phase == "F_FULLFSYNC" && event.witness == progress_identity)
                    .then_some((i, event.site))
            })
            .collect();
        assert_eq!(
            fences.iter().map(|(_, site)| *site).collect::<Vec<_>>(),
            [STAGE_SEAL, PROGRESS_APPEND, INSTALL_SEAL],
            "{fences:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| event.phase != "F_FULLFSYNC" || !leaves.contains(&event.witness)),
            "a staged leaf used a native device flush"
        );
        let stage = &events[..fences[0].0];
        assert!(stage.iter().any(|event| event.site == STAGE_SEAL
            && event.phase == "directory-synced"
            && event.synced == identity(&transaction)));
        // The transaction, and the workspace root once for all the parents in it.
        assert_eq!(
            stage
                .iter()
                .filter(|event| event.site == STAGE_SEAL && event.phase == "directory-synced")
                .count(),
            2
        );
        let file_syncs: Vec<_> = stage
            .iter()
            .filter(|event| event.site == STAGE_SEAL && event.phase == "file-synced")
            .map(|event| event.synced)
            .collect();
        assert_eq!(file_syncs.len(), FILES);
        assert_eq!(file_syncs.into_iter().collect::<BTreeSet<_>>(), leaves);

        // Both sides of the moves must be synced before the install seal, even
        // when directory fds were spilled due to pressure.
        let installed = &events[fences[1].0 + 1..fences[2].0];
        let synced_parents: BTreeSet<_> = installed
            .iter()
            .filter(|event| event.site == INSTALL_SEAL && event.phase == "directory-synced")
            .map(|event| event.synced)
            .collect();
        assert!(synced_parents.contains(&identity(&transaction)));
        for parent in &parents {
            assert!(
                synced_parents.contains(&identity(&workspace.join(parent))),
                "{parent} not synced before install seal"
            );
        }
    }

    #[test]
    fn wide_checkout_native_flush_counts_with_64_descriptors() {
        wide_checkout(64);
    }

    #[test]
    fn wide_checkout_native_flush_counts_with_256_descriptors() {
        wide_checkout(256);
    }
}
