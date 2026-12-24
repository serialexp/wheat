//! The `wheat-server` binary's own command line: `hash-token`, listening safeguards,
//! choosing what to serve, and explicitly initializing a shared content store.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::fs;
use std::io::Write as _;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::net::TcpListener;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn server() -> Command {
    Command::new(env!("CARGO_BIN_EXE_wheat-server"))
}

fn hash_token(stdin: &[u8]) -> Output {
    let mut child = server()
        .arg("hash-token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn hash_token_prints_the_hash_of_one_line() {
    let expected = format!("{}\n", blake3::hash(b"secret-token").to_hex());
    for input in [&b"secret-token"[..], b"secret-token\n", b"secret-token\r\n"] {
        let output = hash_token(input);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

#[test]
fn hash_token_refuses_empty_and_multi_line_input() {
    for input in [&b""[..], b"\n", b"one\ntwo\n"] {
        let output = hash_token(input);
        assert!(!output.status.success(), "accepted {input:?}");
    }
}

#[test]
fn an_open_server_will_not_listen_publicly() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("repo");
    std::fs::create_dir(&data_dir).unwrap();
    let output = server()
        .args(["--listen", "0.0.0.0:0", "--data-dir"])
        .arg(&data_dir)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("without authentication"), "{stderr}");
}

#[test]
fn a_bad_config_file_stops_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("wheat-server.toml");
    std::fs::write(
        &config,
        "[[auth.principals]]\nname = \"a\"\ntoken_hashes = [\"nope\"]\n",
    )
    .unwrap();
    let output = server()
        .args(["--data-dir"])
        .arg(dir.path())
        .arg("--config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("64 hex digits"), "{stderr}");
}
#[test]
fn a_repos_dir_that_is_not_a_directory_stops_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let output = server()
        .args(["--listen", "127.0.0.1:0", "--repos-dir"])
        .arg(dir.path().join("missing"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("is not a directory"), "{stderr}");
}

#[test]
fn a_repos_dir_serves_instead_of_a_data_dir() {
    let dir = tempfile::tempdir().unwrap();
    let output = server()
        .arg("--repos-dir")
        .arg(dir.path())
        .arg("--data-dir")
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot be used with"), "{stderr}");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn init_content(repos: &Path) -> Output {
    server()
        .args(["init-content", "--repos-dir"])
        .arg(repos)
        .output()
        .unwrap()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn init_content_creates_only_the_shared_store_and_exits() {
    let repos = tempfile::tempdir().unwrap();
    let output = init_content(repos.path());
    assert!(output.status.success(), "{output:?}");
    for sibling in ["names", "networks", ".wheat-imports"] {
        assert!(!repos.path().join(sibling).exists(), "created {sibling}");
    }
    let repositories = wheat_store::RepositoriesDirectory::new(repos.path());
    repositories.open_content().unwrap().close().unwrap();
    let serve = serve_with_port_taken(repos.path());
    assert_reached_listener(&serve);

    let repeat = init_content(repos.path());
    assert!(!repeat.status.success(), "{repeat:?}");
    repositories.open_content().unwrap().close().unwrap();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn init_content_refuses_even_an_empty_existing_content_directory() {
    let repos = tempfile::tempdir().unwrap();
    let content = repos.path().join("content");
    fs::create_dir(&content).unwrap();

    let output = init_content(repos.path());
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(content.to_string_lossy().as_ref()),
        "{stderr}"
    );
    assert_eq!(fs::read_dir(&content).unwrap().count(), 0);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn init_content_refuses_a_dangling_content_symlink() {
    let repos = tempfile::tempdir().unwrap();
    let content = repos.path().join("content");
    let target = repos.path().join("missing-target");
    std::os::unix::fs::symlink(&target, &content).unwrap();

    let output = init_content(repos.path());
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(content.to_string_lossy().as_ref()),
        "{stderr}"
    );
    assert!(!target.exists());
    assert_eq!(fs::read_link(content).unwrap(), target);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn init_content_refuses_existing_repositories_with_missing_content() {
    for sibling in ["names", "networks", ".wheat-imports"] {
        let repos = tempfile::tempdir().unwrap();
        let evidence = repos.path().join(sibling);
        fs::create_dir(&evidence).unwrap();
        let marker = evidence.join("marker");
        fs::write(&marker, b"evidence").unwrap();

        let output = init_content(repos.path());
        assert!(!output.status.success(), "accepted {sibling}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("content"), "{stderr}");
        assert!(!repos.path().join("content").exists());
        assert_eq!(fs::read(&marker).unwrap(), b"evidence");
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn init_content_requires_an_existing_repositories_directory() {
    let parent = tempfile::tempdir().unwrap();
    let repos = parent.path().join("missing");
    let output = init_content(&repos);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(repos.to_string_lossy().as_ref()),
        "{stderr}"
    );
    assert!(!repos.exists());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn init_content_rejects_serving_options() {
    let repos = tempfile::tempdir().unwrap();
    let output = server()
        .args(["init-content", "--repos-dir"])
        .arg(repos.path())
        .args(["--listen", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unexpected argument '--listen'"),
        "{stderr}"
    );
    assert_eq!(fs::read_dir(repos.path()).unwrap().count(), 0);
}

/// Holding the port makes the server exit even if it starts serving. The CLI
/// does not attempt to bind until after it has opened the registry.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn serve_with_port_taken(repos: &Path) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    server()
        .arg("--listen")
        .arg(listener.local_addr().unwrap().to_string())
        .arg("--repos-dir")
        .arg(repos)
        .output()
        .unwrap()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn assert_reached_listener(output: &Output) {
    assert!(!output.status.success(), "the port is taken: {output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("AddrInUse"), "{stderr}");
}

#[cfg(target_os = "macos")]
#[test]
fn serving_without_shared_content_explains_how_to_initialize_it() {
    let repos = tempfile::tempdir().unwrap();
    let content = repos.path().join("content");
    let output = serve_with_port_taken(repos.path());
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(content.to_string_lossy().as_ref()),
        "{stderr}"
    );
    assert!(
        stderr.contains("wheat-server init-content --repos-dir"),
        "{stderr}"
    );
    assert!(!content.exists(), "serving must not provision content");
}

#[cfg(target_os = "linux")]
#[test]
fn serving_still_provisions_missing_shared_content_on_linux() {
    let repos = tempfile::tempdir().unwrap();
    let output = serve_with_port_taken(repos.path());
    assert_reached_listener(&output);
    assert!(repos.path().join("content").is_dir(), "{output:?}");
    let repositories = wheat_store::RepositoriesDirectory::new(repos.path());
    repositories.open_content().unwrap().close().unwrap();
}
