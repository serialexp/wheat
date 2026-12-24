//! Helpers for tests that run `wheat` against an in-process wheat-server.
//!
//! Each test binary uses a different part of this module.
#![allow(dead_code)]

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use serde_json::Value;
use wheat_server::quiesce::Quiesced;
use wheat_server::registry::Registry;
use wheat_server::server::{ServerConfig, run_until};
use wheat_store::RepositoriesDirectory;

pub mod sides;

/// Runs `wheat` in `cwd` and insists that it succeeds.
pub fn ok(cwd: &Path, stores: &Path, config: &Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_wheat"))
        .current_dir(cwd)
        .args(args)
        .env("WHEAT_STORE_HOME", stores)
        .env("XDG_CONFIG_HOME", config)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wheat {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// Runs `wheat` in `cwd`, insists that it fails, and returns what it printed.
pub fn fails(cwd: &Path, stores: &Path, config: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_wheat"))
        .current_dir(cwd)
        .args(args)
        .env("WHEAT_STORE_HOME", stores)
        .env("XDG_CONFIG_HOME", config)
        .output()
        .unwrap();
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.status.success(),
        "wheat {args:?} succeeded:\n{printed}"
    );
    printed
}

/// Runs `wheat --format json`, insists that it fails, and returns its document.
pub fn fails_json(cwd: &Path, stores: &Path, config: &Path, args: &[&str]) -> Value {
    let args: Vec<&str> = ["--format", "json"].iter().chain(args).copied().collect();
    let output = Command::new(env!("CARGO_BIN_EXE_wheat"))
        .current_dir(cwd)
        .args(&args)
        .env("WHEAT_STORE_HOME", stores)
        .env("XDG_CONFIG_HOME", config)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "wheat {args:?} succeeded:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Runs `wheat --format json` and returns its `result`.
pub fn ok_json(cwd: &Path, stores: &Path, config: &Path, args: &[&str]) -> Value {
    let args: Vec<&str> = ["--format", "json"].iter().chain(args).copied().collect();
    let output = ok(cwd, stores, config, &args);
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    document["result"].clone()
}

/// Writes a Wheat config with a test actor under `config`.
pub fn write_config(config: &Path) {
    fs::create_dir_all(config.join("wheat")).unwrap();
    fs::write(
        config.join("wheat/config.json"),
        r#"{"format":"wheat-config","version":2,"actor":{"name":"Test","email":"test@example.com"}}"#,
    )
    .unwrap();
}

pub fn workspace_store(workspace: &Path) -> PathBuf {
    wheat_client::workspace_metadata::WorkspaceMetadata::read(workspace)
        .unwrap()
        .store
        .path
}

pub fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test Author")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test Author")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A wheat-server serving one empty repository as `team/repo`. It stops when
/// this is dropped.
pub struct Server {
    pub url: String,
    pub addr: SocketAddr,
    /// What the server serves.
    pub registry: Arc<Registry>,
    /// The served repository's directory, or the repositories directory served.
    pub store: PathBuf,
    runtime: tokio::runtime::Runtime,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Server {
    /// Holds the served repository still; see [`Registry::quiesce`].
    pub fn quiesce(&self) -> Quiesced {
        self.runtime
            .block_on(self.registry.quiesce("team/repo"))
            .unwrap()
            .unwrap()
    }
}

/// Creates an empty repository under `root` and serves it.
pub fn serve(root: &Path, config: &Path) -> Server {
    serve_configured(root, config, ServerConfig::new())
}

/// Like [`serve`], with the server configured by `server`.
pub fn serve_configured(root: &Path, config: &Path, server: ServerConfig) -> Server {
    let server_stores = root.join("server-stores");
    let source = root.join("source");
    ok(
        root,
        &server_stores,
        config,
        &["init", source.to_str().unwrap()],
    );
    serve_store_configured(&workspace_store(&source), server)
}

/// Serves the repository in `store` as `team/repo`.
pub fn serve_store(store: &Path) -> Server {
    serve_store_configured(store, ServerConfig::new())
}

/// Like [`serve_store`], with the server configured by `server`.
pub fn serve_store_configured(store: &Path, server: ServerConfig) -> Server {
    let registry = Registry::single_named("team/repo".to_owned(), store).unwrap();
    serve_registry(registry, store, server)
}

/// Creates a fresh repositories directory with its shared content initialized.
pub fn create_repos_dir(repos: &Path) -> anyhow::Result<RepositoriesDirectory> {
    fs::create_dir(repos)?;
    let directory = RepositoriesDirectory::new(repos);
    directory.initialize_content()?.close()?;
    Ok(directory)
}

/// Serves every repository in an initialized repositories directory; [`Server::url`]
/// names `team/repo`, which need not exist.
pub fn serve_repos_dir(repos: &Path) -> Server {
    serve_repos_dir_configured(repos, ServerConfig::new())
}

/// Like [`serve_repos_dir`], with the server configured by `server`.
pub fn serve_repos_dir_configured(repos: &Path, server: ServerConfig) -> Server {
    let registry = Registry::from_repos_dir(repos, Default::default()).unwrap();
    serve_registry(registry, repos, server)
}

fn serve_registry(registry: Registry, store: &Path, server: ServerConfig) -> Server {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let registry = Arc::new(registry);
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let served = Arc::clone(&registry);
    runtime.spawn(async move {
        run_until(
            "127.0.0.1:0".parse().unwrap(),
            served,
            server,
            ready_tx,
            shutdown_rx,
        )
        .await
        .unwrap();
    });
    let addr: SocketAddr = runtime.block_on(ready_rx).unwrap();
    Server {
        url: format!("wheat://{addr}/team/repo"),
        addr,
        registry,
        store: store.to_path_buf(),
        runtime,
        _shutdown: shutdown,
    }
}

/// A TCP proxy in front of a [`Server`] that, the first time the server answers a
/// publish, drops the connection instead of passing the `PublishResult` on: the
/// publish went through, and the client never hears so.
pub struct LosesFirstPublishResult {
    pub url: String,
    dropped: Arc<AtomicBool>,
}

impl LosesFirstPublishResult {
    pub fn start(server: &Server) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("wheat://{}/team/repo", listener.local_addr().unwrap());
        let dropped = Arc::new(AtomicBool::new(false));
        let upstream = server.addr;
        let flag = dropped.clone();
        thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.unwrap();
                let server = TcpStream::connect(upstream).unwrap();
                let (mut up_from, mut up_to) =
                    (client.try_clone().unwrap(), server.try_clone().unwrap());
                thread::spawn(move || {
                    let _ = io::copy(&mut up_from, &mut up_to);
                    let _ = up_to.shutdown(Shutdown::Write);
                });
                let flag = flag.clone();
                thread::spawn(move || forward_server_frames(server, client, &flag));
            }
        });
        Self { url, dropped }
    }

    /// Whether a `PublishResult` was dropped.
    pub fn dropped(&self) -> bool {
        self.dropped.load(Ordering::SeqCst)
    }
}

/// Passes the server's upgrade response and then its frames on to the client, unless
/// a frame is the first `PublishResult`: then both connections are shut down.
fn forward_server_frames(mut server: TcpStream, mut client: TcpStream, dropped: &AtomicBool) {
    let shut = |server: &TcpStream, client: &TcpStream| {
        let _ = server.shutdown(Shutdown::Both);
        let _ = client.shutdown(Shutdown::Both);
    };
    // The upgrade response ends at the first blank line.
    let mut response = Vec::new();
    let mut byte = [0; 1];
    while !response.ends_with(b"\r\n\r\n") {
        if server.read_exact(&mut byte).is_err() {
            return shut(&server, &client);
        }
        response.push(byte[0]);
    }
    if client.write_all(&response).is_err() {
        return shut(&server, &client);
    }
    loop {
        // A server frame is unmasked: two header bytes, then any extended length.
        let mut frame = vec![0; 2];
        if server.read_exact(&mut frame).is_err() {
            return shut(&server, &client);
        }
        let extended = match frame[1] & 0x7f {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        frame.resize(2 + extended, 0);
        if server.read_exact(&mut frame[2..]).is_err() {
            return shut(&server, &client);
        }
        let length = match extended {
            0 => u64::from(frame[1] & 0x7f),
            _ => frame[2..]
                .iter()
                .fold(0, |length, &byte| length << 8 | u64::from(byte)),
        };
        let header = frame.len();
        frame.resize(header + length as usize, 0);
        if server.read_exact(&mut frame[header..]).is_err() {
            return shut(&server, &client);
        }
        let binary = frame[0] & 0x0f == 2;
        let publish_result = binary && frame.get(header) == Some(&0x49);
        if publish_result && !dropped.swap(true, Ordering::SeqCst) {
            return shut(&server, &client);
        }
        if client.write_all(&frame).is_err() {
            return shut(&server, &client);
        }
    }
}
