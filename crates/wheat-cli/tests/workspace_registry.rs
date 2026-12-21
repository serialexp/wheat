use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::Value;

fn wheat(workspace: &Path, stores: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_wheat"))
        .arg("--workspace")
        .arg(workspace)
        .args(args)
        .env("WHEAT_STORE_HOME", stores)
        .env("XDG_CONFIG_HOME", stores.join("config"))
        .output()
        .unwrap()
}

fn ok(workspace: &Path, stores: &Path, args: &[&str]) -> std::process::Output {
    let output = wheat(workspace, stores, args);
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn workspace_store(workspace: &Path) -> PathBuf {
    wheat_client::workspace_metadata::WorkspaceMetadata::read(workspace)
        .unwrap()
        .store
        .path
}

#[test]
fn local_clone_reuses_store_lists_workspaces_and_unregister_preserves_files() {
    let root = tempfile::tempdir().unwrap();
    let stores = root.path().join("stores");
    let first = root.path().join("first");
    let second = root.path().join("second");

    ok(root.path(), &stores, &["init", first.to_str().unwrap()]);
    fs::write(first.join("untracked.txt"), b"preserve me\n").unwrap();
    ok(
        root.path(),
        &stores,
        &["clone", first.to_str().unwrap(), second.to_str().unwrap()],
    );

    assert_eq!(workspace_store(&first), workspace_store(&second));
    let first_meta = wheat_client::workspace_metadata::WorkspaceMetadata::read(&first).unwrap();
    let second_meta = wheat_client::workspace_metadata::WorkspaceMetadata::read(&second).unwrap();
    assert_ne!(first_meta.workspace_id, second_meta.workspace_id);

    let listed = ok(&first, &stores, &["--format", "json", "workspace", "list"]);
    let document: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let rows = document["result"]["workspaces"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().filter(|row| row["current"] == true).count(), 1);
    assert!(rows.iter().all(|row| row["status"] == "attached"));

    ok(&first, &stores, &["status"]);
    assert!(first.join(".wheat/stat.sqlite").is_file());
    ok(&first, &stores, &["workspace", "unregister"]);
    assert!(!first.join(".wheat").exists());
    assert_eq!(
        fs::read(first.join("untracked.txt")).unwrap(),
        b"preserve me\n"
    );
    ok(&second, &stores, &["status"]);

    let listed = ok(&second, &stores, &["--format", "json", "workspace", "list"]);
    let document: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        document["result"]["workspaces"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn copied_workspace_identity_is_rejected_without_replacing_the_original_pin() {
    let root = tempfile::tempdir().unwrap();
    let stores = root.path().join("stores");
    let original = root.path().join("original");
    let copied = root.path().join("copied");
    ok(root.path(), &stores, &["init", original.to_str().unwrap()]);
    fs::create_dir(&copied).unwrap();
    fs::create_dir(copied.join(".wheat")).unwrap();
    fs::copy(
        original.join(".wheat/workspace.meta"),
        copied.join(".wheat/workspace.meta"),
    )
    .unwrap();

    let failed = wheat(&copied, &stores, &["status"]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("already active"));

    let listed = ok(
        &original,
        &stores,
        &["--format", "json", "workspace", "list"],
    );
    let document: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let rows = document["result"]["workspaces"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["path"],
        original.canonicalize().unwrap().to_string_lossy().as_ref()
    );
}

#[test]
fn unregister_refuses_unknown_control_entries_without_removing_pin() {
    let root = tempfile::tempdir().unwrap();
    let stores = root.path().join("stores");
    let workspace = root.path().join("workspace");
    ok(root.path(), &stores, &["init", workspace.to_str().unwrap()]);
    fs::write(workspace.join(".wheat/unknown"), b"keep").unwrap();

    let failed = wheat(&workspace, &stores, &["workspace", "unregister"]);
    assert!(!failed.status.success());
    assert!(workspace.join(".wheat/workspace.meta").is_file());
    assert!(workspace.join(".wheat/unknown").is_file());

    let listed = ok(
        &workspace,
        &stores,
        &["--format", "json", "workspace", "list"],
    );
    let document: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        document["result"]["workspaces"].as_array().unwrap().len(),
        1
    );
}

#[cfg(unix)]
#[test]
fn embedded_store_must_not_be_redirected_by_a_symlink() {
    let root = tempfile::tempdir().unwrap();
    let stores = root.path().join("stores");
    let workspace = root.path().join("workspace");
    ok(
        root.path(),
        &stores,
        &["init", "--store-in-workspace", workspace.to_str().unwrap()],
    );
    let embedded = workspace.join(".wheat/store");
    let redirected = root.path().join("redirected-store");
    fs::rename(&embedded, &redirected).unwrap();
    let index = redirected.join("frontiers.sqlite");
    fs::remove_file(&index).unwrap();
    std::os::unix::fs::symlink(&redirected, &embedded).unwrap();
    let failed = wheat(&workspace, &stores, &["status"]);
    assert!(
        !failed.status.success(),
        "followed a redirected embedded store"
    );
    assert!(
        !index.exists(),
        "opening the redirected store recreated its index"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("embedded Wheat store"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn private_store_index_refuses_redirected_sidecars() {
    let root = tempfile::tempdir().unwrap();
    let stores = root.path().join("stores");
    let workspace = root.path().join("workspace");
    ok(
        root.path(),
        &stores,
        &["init", "--store-in-workspace", workspace.to_str().unwrap()],
    );
    let outside = root.path().join("outside");
    fs::write(&outside, b"keep").unwrap();
    std::os::unix::fs::symlink(
        &outside,
        workspace.join(".wheat/store/frontiers.sqlite-wal"),
    )
    .unwrap();

    let failed = wheat(&workspace, &stores, &["status"]);
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("invalid Wheat store index entry"),
        "{stderr}"
    );
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
}

#[cfg(unix)]
#[test]
fn private_store_packed_locator_refuses_redirected_sidecars() {
    let root = tempfile::tempdir().unwrap();
    let stores = root.path().join("stores");
    let workspace = root.path().join("workspace");
    ok(
        root.path(),
        &stores,
        &["init", "--store-in-workspace", workspace.to_str().unwrap()],
    );
    let outside = root.path().join("outside");
    fs::write(&outside, b"keep").unwrap();
    std::os::unix::fs::symlink(
        &outside,
        workspace.join(".wheat/store/storage/packed/catalog-locator.sqlite3-wal"),
    )
    .unwrap();

    let failed = wheat(&workspace, &stores, &["status"]);
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("invalid private Wheat store file"),
        "{stderr}"
    );
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
}
#[cfg(unix)]
fn assert_status_refuses_private_write_leaf(
    leaf: &str,
    redirect: impl FnOnce(&std::path::Path, &std::path::Path),
    existing: bool,
) {
    let root = tempfile::tempdir().unwrap();
    let stores = root.path().join("stores");
    let workspace = root.path().join("workspace");
    ok(
        root.path(),
        &stores,
        &["init", "--store-in-workspace", workspace.to_str().unwrap()],
    );
    let leaf = workspace.join(".wheat/store").join(leaf);
    if leaf.exists() {
        fs::remove_file(&leaf).unwrap();
    }
    let outside = root.path().join("outside");
    if existing {
        fs::write(&outside, b"keep").unwrap();
    }
    redirect(&outside, &leaf);
    let status = wheat(&workspace, &stores, &["status"]);
    if existing {
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
    } else {
        assert!(!outside.exists(), "status created a file outside the store");
    }
    assert!(
        !status.status.success(),
        "status accepted {}",
        leaf.display()
    );
    assert!(
        leaf.symlink_metadata().is_ok(),
        "status removed the invalid entry"
    );
}

#[cfg(unix)]
#[test]
fn status_refuses_redirected_repository_lock() {
    assert_status_refuses_private_write_leaf(
        "repository.lock",
        |target, leaf| std::os::unix::fs::symlink(target, leaf).unwrap(),
        false,
    );
}

#[cfg(unix)]
#[test]
fn status_refuses_redirected_catalog_session() {
    assert_status_refuses_private_write_leaf(
        "storage/packed/catalog.session",
        |target, leaf| std::os::unix::fs::symlink(target, leaf).unwrap(),
        true,
    );
}

#[cfg(unix)]
#[test]
fn status_refuses_multiply_linked_write_leaves() {
    for leaf in [
        "repository.lock",
        "storage/packed/catalog.session",
        "storage/packed/catalog.lock",
    ] {
        assert_status_refuses_private_write_leaf(
            leaf,
            |target, leaf| fs::hard_link(target, leaf).unwrap(),
            true,
        );
    }
}
