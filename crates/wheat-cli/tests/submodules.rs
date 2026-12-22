#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Git submodules in a Wheat workspace: a gitlink imports as a submodule entry whose
//! directory Wheat makes and never writes into, status and diff follow the commit
//! checked out there, nested repositories are boundaries, materialization never buries
//! a checkout, and `wheat submodule update` clones only what `.gitmodules` safely
//! describes.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .env("GIT_AUTHOR_NAME", "Wheat Test")
        .env("GIT_AUTHOR_EMAIL", "wheat@example.invalid")
        .env("GIT_COMMITTER_NAME", "Wheat Test")
        .env("GIT_COMMITTER_EMAIL", "wheat@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-02T03:04:05Z")
        .env("GIT_COMMITTER_DATE", "2026-01-02T03:04:05Z")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

/// A Git repository holding a superproject with branches, the library its
/// submodule names, and a Wheat workspace imported from it.
struct Fixture {
    root: tempfile::TempDir,
    library: PathBuf,
    /// The library's first commit, which `main` pins.
    first: String,
    /// The library's second commit.
    second: String,
    workspace: PathBuf,
}

impl Fixture {
    /// The superproject's `main` pins the library's first commit at `vendor/lib`;
    /// `file` has a regular file there instead, and `gone` nothing. Those two are
    /// histories of their own, so `main` has no descendant frontier to follow.
    /// `gitmodules` is the `.gitmodules` every branch has.
    fn new(gitmodules: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let library = root.path().join("lib");
        git(root.path(), &["init", "-q", "-b", "main", "lib"]);
        fs::write(library.join("lib.txt"), "one\n").unwrap();
        git(&library, &["add", "lib.txt"]);
        git(&library, &["commit", "-qm", "one"]);
        let first = git(&library, &["rev-parse", "HEAD"]);
        fs::write(library.join("lib.txt"), "two\n").unwrap();
        git(&library, &["commit", "-qam", "two"]);
        let second = git(&library, &["rev-parse", "HEAD"]);

        let source = root.path().join("super");
        git(root.path(), &["init", "-q", "-b", "main", "super"]);
        fs::write(source.join("readme.txt"), "super\n").unwrap();
        fs::write(source.join(".gitmodules"), gitmodules).unwrap();
        git(&source, &["add", "readme.txt", ".gitmodules"]);
        let gitlink = format!("160000,{first},vendor/lib");
        git(&source, &["update-index", "--add", "--cacheinfo", &gitlink]);
        git(&source, &["commit", "-qm", "with lib"]);
        git(&source, &["checkout", "-q", "--orphan", "file"]);
        git(&source, &["rm", "-q", "--cached", "vendor/lib"]);
        fs::create_dir_all(source.join("vendor")).unwrap();
        fs::write(source.join("vendor/lib"), "now a file\n").unwrap();
        git(&source, &["add", "vendor/lib"]);
        git(&source, &["commit", "-qm", "lib becomes a file"]);
        git(&source, &["checkout", "-q", "main"]);
        git(&source, &["checkout", "-q", "--orphan", "gone"]);
        git(&source, &["rm", "-q", "--cached", "vendor/lib"]);
        git(&source, &["commit", "-qm", "drop lib"]);
        git(&source, &["checkout", "-q", "main"]);

        let workspace = root.path().join("workspace");
        let fixture = Self {
            library,
            first,
            second,
            workspace,
            root,
        };
        let config = fixture.root.path().join("config/wheat");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("config.json"),
            r#"{"format":"wheat-config","version":2,"actor":{"name":"Test","email":"test@example.com"}}"#,
        )
        .unwrap();
        fixture.ok(&[
            "import",
            source.to_str().unwrap(),
            fixture.workspace.to_str().unwrap(),
            "--branch",
            "refs/heads/main",
        ]);
        fixture
    }

    fn wheat(&self, arguments: &[&str]) -> Output {
        self.wheat_with(arguments, &[])
    }

    fn wheat_with(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_wheat"))
            .current_dir(self.root.path())
            .arg("--workspace")
            .arg(&self.workspace)
            .args(arguments)
            .env("WHEAT_STORE_HOME", self.root.path().join("stores"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("https_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY")
            .envs(environment.iter().copied())
            .output()
            .unwrap()
    }

    fn ok(&self, arguments: &[&str]) -> Output {
        let output = self.wheat(arguments);
        assert!(
            output.status.success(),
            "wheat {arguments:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn stdout(&self, arguments: &[&str]) -> String {
        String::from_utf8(self.ok(arguments).stdout).unwrap()
    }

    fn json(&self, arguments: &[&str]) -> Value {
        let mut all = vec!["--format=json"];
        all.extend_from_slice(arguments);
        let document: Value = serde_json::from_slice(&self.ok(&all).stdout).unwrap();
        document["result"].clone()
    }

    /// Runs `wheat`, which must fail, and returns its standard error.
    fn refused(&self, arguments: &[&str]) -> String {
        let output = self.wheat(arguments);
        assert!(
            !output.status.success(),
            "wheat {arguments:?} succeeded:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8(output.stderr).unwrap()
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.workspace.join(relative)
    }

    /// Checks the library out at `vendor/lib` by hand, at `commit`, as a user would
    /// with Git.
    fn check_out_by_hand(&self, commit: &str) {
        let target = self.path("vendor/lib");
        if target.exists() {
            fs::remove_dir(&target).unwrap();
        }
        git(
            self.root.path(),
            &[
                "clone",
                "-q",
                self.library.to_str().unwrap(),
                target.to_str().unwrap(),
            ],
        );
        git(&target, &["checkout", "-q", "--detach", commit]);
    }
}

const GITMODULES: &str =
    "[submodule \"lib\"]\n\tpath = vendor/lib\n\turl = https://example.invalid/lib.git\n";

fn changes(status: &Value) -> Vec<(String, String, String)> {
    status["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| {
            (
                change["path"].as_str().unwrap().to_owned(),
                change["baseline"]["kind"].as_str().unwrap().to_owned(),
                change["workspace"]["kind"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            )
        })
        .collect()
}

#[test]
fn the_checked_out_commit_is_the_submodule_value_status_diff_add_and_push_use() {
    let fixture = Fixture::new(GITMODULES);
    // Import makes the submodule's directory, empty: not initialized, and unchanged.
    let directory = fixture.path("vendor/lib");
    assert!(directory.is_dir());
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    assert!(changes(&fixture.json(&["status"])).is_empty());

    // Checked out at the pinned commit, it is still unchanged.
    fixture.check_out_by_hand(&fixture.first);
    assert!(changes(&fixture.json(&["status"])).is_empty());

    // Moved to another commit, it is modified, and the diff names both commits.
    git(&directory, &["checkout", "-q", "--detach", &fixture.second]);
    let status = fixture.json(&["status"]);
    assert_eq!(
        changes(&status),
        [(
            "vendor/lib".to_owned(),
            "GitSubmodule".to_owned(),
            "GitSubmodule".to_owned()
        )]
    );
    assert!(
        status["untracked"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| !entry["path"].as_str().unwrap().starts_with("vendor/lib")),
        "the checkout's files are not untracked files: {status}"
    );
    let diff = fixture.stdout(&["diff"]);
    assert!(
        diff.contains(&format!(
            "Submodule commit changed ({} -> {})",
            fixture.first, fixture.second
        )),
        "{diff}"
    );
    let document = fixture.json(&["diff"]);
    assert_eq!(
        document["files"][0]["presentation"],
        serde_json::json!({ "type": "git_submodule", "old": fixture.first, "new": fixture.second })
    );

    // Its files are Git's: naming one is refused.
    let refused = fixture.refused(&["add", "vendor/lib/lib.txt"]);
    assert!(
        refused.contains("inside the nested Git repository vendor/lib"),
        "{refused}"
    );

    // Adding the path records the new commit, and the workspace is clean again.
    fixture.ok(&["change", "new", "-m", "bump lib"]);
    fixture.ok(&["add", "vendor/lib"]);
    assert!(changes(&fixture.json(&["status"])).is_empty());
    assert_eq!(git(&directory, &["rev-parse", "HEAD"]), fixture.second);

    // Pushed to Git, the entry is a gitlink to that commit, and `.gitmodules` an
    // ordinary file.
    let remote = fixture.root.path().join("remote.git");
    git(fixture.root.path(), &["init", "-q", "--bare", "remote.git"]);
    fixture.ok(&["push", remote.to_str().unwrap(), "--to", "refs/heads/main"]);
    let tree = git(&remote, &["ls-tree", "-r", "refs/heads/main"]);
    assert!(
        tree.contains(&format!("160000 commit {}\tvendor/lib", fixture.second)),
        "{tree}"
    );
    assert!(tree.contains("100644 blob"), "{tree}");
    assert!(tree.contains("\t.gitmodules"), "{tree}");
    git(&remote, &["fsck", "--no-dangling"]);
}

#[test]
fn a_nested_repository_is_a_boundary_status_reports_and_add_refuses() {
    let fixture = Fixture::new(GITMODULES);
    let nested = fixture.path("tools/other");
    fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    fs::write(nested.join("tool.txt"), "tool\n").unwrap();
    // A worktree's `.git` is a file; it is a boundary just the same.
    let worktree = fixture.path("linked");
    fs::create_dir_all(&worktree).unwrap();
    fs::write(worktree.join(".git"), "gitdir: /nowhere\n").unwrap();
    fs::write(worktree.join("inside.txt"), "inside\n").unwrap();
    fs::write(fixture.path("plain.txt"), "plain\n").unwrap();

    let output = fixture.ok(&["--format=json", "status"]);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    let diagnostics = status["result"]["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics.contains(&Value::from("nested git repository ignored: tools/other")),
        "{diagnostics:?}"
    );
    assert!(
        diagnostics.contains(&Value::from("nested git repository ignored: linked")),
        "{diagnostics:?}"
    );
    let untracked = status["result"]["untracked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert!(untracked.contains(&"plain.txt".to_owned()), "{untracked:?}");
    assert!(
        untracked
            .iter()
            .all(|path| !path.starts_with("tools/other") && !path.starts_with("linked")),
        "{untracked:?}"
    );

    let refused = fixture.refused(&["add", "tools/other"]);
    assert!(
        refused.contains("tools/other is a nested Git repository"),
        "{refused}"
    );
    let refused = fixture.refused(&["add", "linked/inside.txt"]);
    assert!(
        refused.contains("inside the nested Git repository linked"),
        "{refused}"
    );

    // Adding everything takes the plain file and nothing from either repository.
    fixture.ok(&["change", "new", "-m", "plain"]);
    let added = fixture.json(&["add", "."]);
    assert_eq!(added["paths"], 1, "{added}");
    let tree = fixture.stdout(&["status"]);
    assert!(tree.contains("tracked changes: 0"), "{tree}");
}

#[test]
fn materialization_never_buries_a_populated_checkout() {
    let fixture = Fixture::new(GITMODULES);
    let directory = fixture.path("vendor/lib");
    fixture.check_out_by_hand(&fixture.first);

    // A file cannot replace a checkout: the switch is refused before anything moves.
    let refused = fixture.refused(&["switch", "file"]);
    assert!(
        refused.contains("refusing to replace populated submodule checkout \"vendor/lib\""),
        "{refused}"
    );
    assert_eq!(git(&directory, &["rev-parse", "HEAD"]), fixture.first);
    assert_eq!(
        fs::read_to_string(directory.join("lib.txt")).unwrap(),
        "one\n"
    );

    // Dropping the submodule leaves its checkout for the user, which status then
    // reports as a nested repository.
    fixture.ok(&["switch", "gone"]);
    assert_eq!(git(&directory, &["rev-parse", "HEAD"]), fixture.first);
    let output = fixture.ok(&["status"]);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("nested git repository ignored: vendor/lib"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Back on `main` the checkout is the submodule again, untouched and unchanged.
    fixture.ok(&["switch", "main"]);
    assert_eq!(git(&directory, &["rev-parse", "HEAD"]), fixture.first);
    assert!(changes(&fixture.json(&["status"])).is_empty());
}

#[test]
fn materialization_makes_and_releases_empty_submodule_directories() {
    let fixture = Fixture::new(GITMODULES);
    let directory = fixture.path("vendor/lib");
    assert!(directory.is_dir());

    // Not checked out, the submodule's directory becomes the file and back.
    fixture.ok(&["switch", "file"]);
    assert_eq!(fs::read_to_string(&directory).unwrap(), "now a file\n");
    assert!(changes(&fixture.json(&["status"])).is_empty());
    fixture.ok(&["switch", "main"]);
    assert!(directory.is_dir());
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    assert!(changes(&fixture.json(&["status"])).is_empty());

    // Dropped, its empty directory goes with the parent it leaves empty.
    fixture.ok(&["switch", "gone"]);
    assert!(!fixture.path("vendor").exists());
    fixture.ok(&["switch", "main"]);
    assert!(directory.is_dir());

    // A directory the user removed is made again.
    fs::remove_dir(&directory).unwrap();
    let status = fixture.json(&["status"]);
    assert_eq!(status["changes"][0]["deleted"], true, "{status}");
    fixture.ok(&["restore", "vendor/lib"]);
    assert!(directory.is_dir());
    assert!(changes(&fixture.json(&["status"])).is_empty());
}

/// Serves `root` over Git's dumb HTTP protocol on a loopback port until the test
/// ends: enough for `git clone http://…` without the `file://` transport, which
/// submodule checkout refuses.
fn serve(root: PathBuf, before_first_request: impl FnOnce() + Send + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut before_first_request = Some(before_first_request);
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            if reader.read_line(&mut request).is_err() {
                continue;
            }
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                    break;
                }
            }
            let path = request
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .split('?')
                .next()
                .unwrap()
                .trim_start_matches('/')
                .to_owned();
            if let Some(before) = before_first_request.take() {
                before();
            }
            let body = (!path.split('/').any(|part| part == ".."))
                .then(|| fs::read(root.join(&path)).ok())
                .flatten();
            let response = match body {
                Some(body) => {
                    let mut response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    response.extend(body);
                    response
                }
                None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            };
            let _ = stream.write_all(&response);
        }
    });
    port
}

/// Publishes `library` as `lib.git` under a new directory served over HTTP, and
/// returns the server's base URL.
fn publish_library(fixture: &Fixture) -> String {
    publish_library_with(fixture, || {})
}

fn publish_library_with(
    fixture: &Fixture,
    before_first_request: impl FnOnce() + Send + 'static,
) -> String {
    let served = fixture.root.path().join("served");
    fs::create_dir_all(&served).unwrap();
    git(
        &served,
        &[
            "clone",
            "-q",
            "--bare",
            fixture.library.to_str().unwrap(),
            "lib.git",
        ],
    );
    git(&served.join("lib.git"), &["update-server-info"]);
    format!("http://127.0.0.1:{}", serve(served, before_first_request))
}

/// Prepared for the Linux trace audit: setup is untraced, the caller runs checkout.
#[cfg(target_os = "linux")]
pub(crate) fn private_store_trace_fixture() -> (tempfile::TempDir, PathBuf, String) {
    let fixture = Fixture::new("");
    let base = publish_library(&fixture);
    fs::write(
        fixture.path(".gitmodules"),
        "[submodule \"lib\"]\n\tpath = vendor/lib\n\turl = ../lib.git\n",
    )
    .unwrap();
    fixture.ok(&["change", "new", "-m", "describe lib"]);
    fixture.ok(&["add", ".gitmodules"]);
    (fixture.root, fixture.workspace, format!("{base}/super.git"))
}

#[test]
fn submodule_update_clones_the_pinned_commit_and_never_an_orphan() {
    // The URL is only known once the server runs, so the fixture's `.gitmodules` is
    // written afterwards, in the workspace's own change.
    let fixture = Fixture::new("");
    let base = publish_library(&fixture);
    let gitmodules = "[submodule \"lib\"]\n\tpath = vendor/lib\n\turl = ../lib.git\n";
    fs::write(fixture.path(".gitmodules"), gitmodules).unwrap();
    fixture.ok(&["change", "new", "-m", "describe lib"]);
    fixture.ok(&["add", ".gitmodules"]);

    // A relative URL needs the superproject's.
    let refused = fixture.refused(&["submodule", "update"]);
    assert!(refused.contains("is relative"), "{refused}");
    assert!(!fixture.path("vendor/lib/.git").exists());

    let superproject = format!("{base}/super.git");
    let report = fixture.json(&["submodule", "update", "--base-url", &superproject]);
    assert_eq!(
        report["submodules"],
        serde_json::json!([{
            "path": "vendor/lib",
            "commit": fixture.first,
            "outcome": { "type": "checked_out", "url": format!("{base}/lib.git") },
        }])
    );
    // The pinned commit, not the library's newest one, and `.git` stays.
    let directory = fixture.path("vendor/lib");
    assert_eq!(git(&directory, &["rev-parse", "HEAD"]), fixture.first);
    assert!(directory.join(".git").is_dir());
    assert_eq!(
        fs::read_to_string(directory.join("lib.txt")).unwrap(),
        "one\n"
    );
    assert!(changes(&fixture.json(&["status"])).is_empty());

    // Again, it is already there; moved, it is left where the user put it.
    let report = fixture.json(&["submodule", "update", "--base-url", &superproject]);
    assert_eq!(report["submodules"][0]["outcome"]["type"], "current");
    git(&directory, &["checkout", "-q", "--detach", &fixture.second]);
    let report = fixture.json(&["submodule", "update", "--base-url", &superproject]);
    assert_eq!(
        report["submodules"][0]["outcome"],
        serde_json::json!({ "type": "left_at_other_commit", "checked_out": fixture.second })
    );
    assert_eq!(git(&directory, &["rev-parse", "HEAD"]), fixture.second);
}

#[test]
fn submodule_update_never_clones_an_orphan_gitlink() {
    // No `.gitmodules` at all: the gitlink is an orphan.
    let fixture = Fixture::new("");
    let report = fixture.json(&["submodule", "update"]);
    assert_eq!(report["submodules"], serde_json::json!([]));
    let report = fixture.json(&["submodule", "update", "vendor/lib"]);
    assert_eq!(
        report["submodules"][0]["outcome"],
        serde_json::json!({ "type": "not_in_gitmodules" })
    );
    assert_eq!(fs::read_dir(fixture.path("vendor/lib")).unwrap().count(), 0);
    let refused = fixture.refused(&["submodule", "update", "readme.txt"]);
    assert!(
        refused.contains("readme.txt is not a submodule"),
        "{refused}"
    );
}

#[test]
fn submodule_update_refuses_an_unsafe_gitmodules_before_cloning_anything() {
    let marker = tempfile::tempdir().unwrap();
    let touched = marker.path().join("touched");
    for url in [
        format!("file://{}", marker.path().display()),
        format!("ext::sh -c touch% {}", touched.display()),
        "--upload-pack=touch /tmp/x".to_owned(),
        "/srv/lib.git".to_owned(),
        "git://example.invalid/lib.git".to_owned(),
    ] {
        let gitmodules = format!("[submodule \"lib\"]\n\tpath = vendor/lib\n\turl = {url}\n");
        let fixture = Fixture::new(&gitmodules);
        let refused = fixture.refused(&["submodule", "update"]);
        assert!(refused.contains("refusing .gitmodules"), "{url}: {refused}");
        assert_eq!(
            fs::read_dir(fixture.path("vendor/lib")).unwrap().count(),
            0,
            "{url}"
        );
    }
    assert!(!touched.exists());

    let fixture = Fixture::new(
        "[submodule \"lib\"]\n\tpath = ../outside\n\turl = https://example.invalid/lib.git\n",
    );
    let refused = fixture.refused(&["submodule", "update"]);
    assert!(refused.contains("refusing .gitmodules"), "{refused}");
}

#[test]
fn submodule_update_refuses_a_symlinked_parent() {
    let fixture = Fixture::new(GITMODULES);
    let outside = fixture.root.path().join("outside");
    fs::rename(fixture.path("vendor"), &outside).unwrap();
    std::os::unix::fs::symlink(&outside, fixture.path("vendor")).unwrap();

    let refused = fixture.refused(&["submodule", "update"]);
    assert!(refused.contains("symlink"), "{refused}");
    assert_eq!(fs::read_dir(outside.join("lib")).unwrap().count(), 0);
}

#[test]
fn submodule_update_does_not_write_to_a_target_swapped_during_clone() {
    let fixture =
        Fixture::new(&GITMODULES.replace("https://example.invalid/lib.git", "../lib.git"));
    let target = fixture.path("vendor/lib");
    let displaced = fixture.path("vendor/original");
    let outside = fixture.root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("sentinel"), b"untouched").unwrap();
    let base = publish_library_with(&fixture, {
        let (target, displaced, outside) = (target.clone(), displaced.clone(), outside.clone());
        move || {
            fs::rename(&target, &displaced).unwrap();
            std::os::unix::fs::symlink(outside, target).unwrap();
        }
    });

    let refused = fixture.refused(&[
        "submodule",
        "update",
        "--base-url",
        &format!("{base}/super.git"),
    ]);
    assert_eq!(fs::read_link(target).unwrap(), outside);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"untouched");
    assert_eq!(
        fs::read_dir(displaced).unwrap().count(),
        0,
        "Git wrote in the workspace: {refused}"
    );
    assert!(refused.contains("changed"), "{refused}");
}

#[test]
fn submodule_update_refuses_a_parent_replaced_during_clone() {
    let fixture =
        Fixture::new(&GITMODULES.replace("https://example.invalid/lib.git", "../lib.git"));
    let parent = fixture.path("vendor");
    let displaced = fixture.path("original-vendor");
    let base = publish_library_with(&fixture, {
        let (parent, displaced) = (parent.clone(), displaced.clone());
        move || {
            fs::rename(&parent, &displaced).unwrap();
            fs::create_dir(&parent).unwrap();
            fs::create_dir(parent.join("lib")).unwrap();
        }
    });
    let refused = fixture.refused(&[
        "submodule",
        "update",
        "--base-url",
        &format!("{base}/super.git"),
    ]);
    assert!(refused.contains("parent changed"), "{refused}");
    assert_eq!(fs::read_dir(parent.join("lib")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(displaced.join("lib")).unwrap().count(), 0);
    assert!(!fs::read_dir(fixture.path(".wheat")).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".submodule-")
    }));
}

#[test]
fn submodule_update_publishes_into_a_vacant_target() {
    let fixture =
        Fixture::new(&GITMODULES.replace("https://example.invalid/lib.git", "../lib.git"));
    let directory = fixture.path("vendor/lib");
    fs::remove_dir(&directory).unwrap();
    let base = publish_library(&fixture);
    fixture.ok(&[
        "submodule",
        "update",
        "--base-url",
        &format!("{base}/super.git"),
    ]);
    assert_eq!(git(&directory, &["rev-parse", "HEAD"]), fixture.first);
}

#[test]
fn submodule_update_recovers_interrupted_publication_before_observing_current() {
    for (point, mode) in [
        ("submodule-before-device-barrier", None),
        ("submodule-renamed", Some("exit")),
        ("submodule-exchanged", Some("exit")),
    ] {
        let fixture =
            Fixture::new(&GITMODULES.replace("https://example.invalid/lib.git", "../lib.git"));
        let base = publish_library(&fixture);
        let arguments = [
            "submodule",
            "update",
            "--base-url",
            &format!("{base}/super.git"),
        ];
        let mut environment = vec![("WHEAT_TEST_MATERIALIZATION_FAIL_AFTER", point)];
        if let Some(mode) = mode {
            environment.push(("WHEAT_TEST_MATERIALIZATION_FAIL_MODE", mode));
        }
        let output = fixture.wheat_with(&arguments, &environment);
        if mode == Some("exit") {
            assert_eq!(output.status.code(), Some(86), "{output:?}");
        } else {
            assert!(!output.status.success(), "{output:?}");
        }
        let checkout = fixture.path("vendor/lib");
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"]), fixture.first);
        let journal = fixture.path(".wheat/materialization.json");
        assert!(
            journal.is_file(),
            "interrupted publication lost its journal"
        );

        let interrupted_retry = fixture.wheat_with(
            &["submodule", "update"],
            &[(
                "WHEAT_TEST_MATERIALIZATION_FAIL_AFTER",
                "submodule-before-device-barrier",
            )],
        );
        assert!(!interrupted_retry.status.success(), "{interrupted_retry:?}");
        assert!(journal.is_file(), "unsynced retry discarded its journal");
        let evidence = fixture.path("submodule-recovery-evidence");
        fs::create_dir(&evidence).unwrap();
        let retry = fixture.wheat_with(
            &["submodule", "update"],
            &[(
                "WHEAT_PUBLICATION_TEST_TRACE_DIR",
                evidence.to_str().unwrap(),
            )],
        );
        assert!(retry.status.success(), "{retry:?}");
        assert!(
            String::from_utf8_lossy(&retry.stdout).contains("already at"),
            "{retry:?}"
        );
        let counts = crate::publication_order::check_capture(&evidence).unwrap();
        for site in [
            "client.submodule-journal.observed",
            "client.submodule.install",
            "client.submodule-journal.retire",
        ] {
            assert_eq!(counts.get(site), Some(&1), "{counts:?}");
        }
        assert!(!journal.exists());

        fs::write(checkout.join("lib.txt"), b"user edit\n").unwrap();
        let observed = fixture.wheat_with(
            &["submodule", "update"],
            &[(
                "WHEAT_TEST_MATERIALIZATION_FAIL_AFTER",
                "submodule-before-device-barrier",
            )],
        );
        assert!(observed.status.success(), "{observed:?}");
        assert_eq!(fs::read(checkout.join("lib.txt")).unwrap(), b"user edit\n");
        assert!(!journal.exists());
    }
}
