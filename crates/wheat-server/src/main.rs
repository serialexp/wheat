//! Standalone wheat native protocol server.
//!
//! Serves wheat repositories over WebSocket. Each repository is backed by
//! either local file stores or S3-backed packed segments.
//!
//! Usage:
//!   wheat-server --data-dir ./my-repo
//!   wheat-server --data-dir ./my-repo --listen 127.0.0.1:7420
//!   wheat-server --data-dir ./my-repo --store s3-packed  # S3 config from env vars
//!   wheat-server --data-dir ./my-repo --config wheat-server.toml --listen 0.0.0.0:7420
//!   wheat-server --repos-dir ./repos --config wheat-server.toml --listen 0.0.0.0:7420 \
//!     --tls-cert fullchain.pem --tls-key key.pem              # serve wheat+tls://
//!   wheat-server init-content --repos-dir ./repos        # before first serve on macOS
//!   openssl rand -hex 32 | wheat-server hash-token        # hash for token_hashes
//!
//! Without a config file that has an `[auth]` table, the server lets anyone in
//! and so refuses to listen on anything but a loopback address.

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::io::{ErrorKind, Read as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use tracing_subscriber::{Layer as _, layer::SubscriberExt as _, util::SubscriberInitExt as _};

use wheat_server::access::{MAX_AUTH_TOKEN_BYTES, token_hash_hex};
use wheat_server::config::FileConfig;
use wheat_server::registry::{Registry, RegistryLimits};
use wheat_server::server::{ServerConfig, run};
use wheat_store::{ObjectStoreError, RepositoriesDirectory};

#[derive(Clone, Debug, Default, clap::ValueEnum)]
enum StoreMode {
    /// Local filesystem (objects/, content/, repository.head).
    #[default]
    Local,
    /// S3-backed packed segments. Configure via WHEAT_S3_* env vars.
    S3Packed,
}

#[derive(Subcommand)]
enum ServerCommand {
    /// Read a token from stdin and print the hash to put in `token_hashes`.
    HashToken,
    /// Initialize shared content in a new repositories directory, then exit.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    InitContent {
        /// Existing directory with no shared content store or repository state.
        #[arg(long)]
        repos_dir: PathBuf,
    },
}

#[derive(Parser)]
#[command(
    name = "wheat-server",
    about = "Wheat native protocol server",
    version,
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<ServerCommand>,

    /// Directory containing a wheat repository. For `--store local`, this
    /// may be either a loose store (objects/, content/, repository.head) or
    /// a packed store (storage/, repository.head) — auto-detected. For
    /// `--store s3-packed`, the repository.head is read from this directory
    /// while objects and content are stored on S3.
    #[arg(
        long,
        required_unless_present = "repos_dir",
        conflicts_with = "repos_dir"
    )]
    data_dir: Option<PathBuf>,

    /// Serve every repository under this directory (`names/<owner>/<repo>` says
    /// which fork network under `networks/` holds it), each opened when first asked
    /// for and closed when idle. Content is kept once for every network, in
    /// `content/`, which this process holds open while it serves. On macOS, first
    /// run `wheat-server init-content --repos-dir <PATH>` for a new directory.
    #[arg(long, conflicts_with_all = ["name", "store"])]
    repos_dir: Option<PathBuf>,

    /// The directory admin sessions export bundles to and import them from (with
    /// `--repos-dir`). Admin requests name bundles relative to it and reach nothing
    /// outside it; without it the server refuses maintenance operations.
    #[arg(long, requires = "repos_dir")]
    exchange_dir: Option<PathBuf>,

    /// TOML config file. Its `[auth]` table lists principals, their token
    /// hashes and their access per repository.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Address to listen on.
    #[arg(long, default_value = "127.0.0.1:7420")]
    listen: SocketAddr,

    /// Serve TLS (`wheat+tls://`) with the certificate chain in this PEM file: the
    /// server's certificate first, then any intermediates. Without it the server
    /// speaks plain WebSockets, for loopback or behind a proxy that ends TLS.
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<PathBuf>,

    /// The PEM private key for `--tls-cert`.
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,

    /// Optional repository name (defaults to the data directory name).
    #[arg(long)]
    name: Option<String>,

    /// Storage backend for objects and content.
    #[arg(long, value_enum, default_value = "local")]
    store: StoreMode,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `WHEAT_TRACE` / `WHEAT_TRACE_SUMMARY` record spans beside the log, and report
    // when the server is stopped with Ctrl-C.
    let (_span_trace, span_layer) = wheat_trace::SpanTrace::from_env().unzip();
    let log_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(log_filter))
        .with(span_layer)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Some(ServerCommand::HashToken) => {
            println!("{}", hash_token_from_stdin()?);
            return Ok(());
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Some(ServerCommand::InitContent { repos_dir }) => {
            let repositories = RepositoriesDirectory::new(repos_dir);
            repositories
                .initialize_content()
                .and_then(|store| store.close())
                .map_err(|error| {
                    format!(
                        "could not initialize shared content at {}: {error:?}",
                        repositories.content().display()
                    )
                })?;
            return Ok(());
        }
        None => {}
    }
    let file_config = match &cli.config {
        Some(path) => FileConfig::load(path)?,
        None => FileConfig::default(),
    };
    let mut server_config = ServerConfig::from_file(&file_config)?;
    server_config.check_listen_address(cli.listen)?;
    if let (Some(cert), Some(key)) = (&cli.tls_cert, &cli.tls_key) {
        server_config.tls = Some(wheat_server::tls::load_pem(cert, key)?);
    }
    if let Some(exchange_dir) = &cli.exchange_dir {
        if !exchange_dir.is_dir() {
            return Err(format!(
                "--exchange-dir {} is not a directory",
                exchange_dir.display()
            )
            .into());
        }
        server_config.exchange_dir = Some(exchange_dir.clone());
    }

    if let Some(repos_dir) = &cli.repos_dir {
        // A mistyped path would otherwise serve nothing, answering every session that
        // its repository does not exist.
        if !repos_dir.is_dir() {
            return Err(format!("--repos-dir {} is not a directory", repos_dir.display()).into());
        }
        let registry = Registry::from_repos_dir(repos_dir, RegistryLimits::default())
            .map_err(|error| shared_content_open_error(repos_dir, &error))?;
        return serve(cli.listen, registry, server_config).await;
    }
    let data_dir = cli
        .data_dir
        .expect("clap requires --data-dir without --repos-dir");

    let repo_name = cli.name.clone().unwrap_or_else(|| {
        data_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("default")
            .to_string()
    });

    let registry = match cli.store {
        StoreMode::Local => Registry::single_named(repo_name, &data_dir)?,
        StoreMode::S3Packed => {
            let config = s3_config_from_env()?;
            let store = wheat_store::RemotePackedStore::open(&config).await?;
            let heads = wheat_store::LocalPublicationStore::new(data_dir.join("repository.head"));
            Registry::single_with_stores(repo_name, Box::new(store), heads)
        }
    };

    serve(cli.listen, registry, server_config).await
}

fn shared_content_open_error(repos_dir: &Path, error: &ObjectStoreError) -> String {
    let content = RepositoriesDirectory::new(repos_dir).content();
    if cfg!(target_os = "macos")
        && let ObjectStoreError::Io(cause) = error
        && cause.kind() == ErrorKind::NotFound
    {
        return format!(
            "cannot open shared content at {}: {cause}. For a new repositories directory, run \
             `wheat-server init-content --repos-dir <PATH>` with the same --repos-dir. \
             Do not use it to repair an existing repositories directory.",
            content.display()
        );
    }
    format!(
        "cannot open shared content at {}: {error:?}",
        content.display()
    )
}

/// Serves `registry` until interrupted.
async fn serve(
    listen: SocketAddr,
    registry: Registry,
    config: ServerConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::select! {
        served = run(listen, registry, config) => served?,
        stopped = tokio::signal::ctrl_c() => {
            stopped?;
            tracing::info!("interrupted; stopping");
        }
    }
    Ok(())
}

/// Read one token from stdin and return its hash for `token_hashes`. Reading
/// stdin keeps the token out of shell history and `ps`.
fn hash_token_from_stdin() -> Result<String, Box<dyn std::error::Error>> {
    let mut input = Vec::new();
    std::io::stdin()
        .take(MAX_AUTH_TOKEN_BYTES as u64 + 3)
        .read_to_end(&mut input)?;
    let token = input
        .strip_suffix(b"\r\n")
        .or_else(|| input.strip_suffix(b"\n"))
        .unwrap_or(&input);
    if token.is_empty() {
        return Err("no token on stdin".into());
    }
    if token.len() > MAX_AUTH_TOKEN_BYTES {
        return Err(format!("tokens are at most {MAX_AUTH_TOKEN_BYTES} bytes").into());
    }
    if token.contains(&b'\n') {
        return Err("the token must be a single line".into());
    }
    Ok(token_hash_hex(token))
}

fn s3_config_from_env() -> Result<wheat_store::RemotePackedStoreConfig, Box<dyn std::error::Error>>
{
    let endpoint = std::env::var("WHEAT_S3_ENDPOINT")
        .map_err(|_| "WHEAT_S3_ENDPOINT must be set for --store s3-packed")?;
    let bucket = std::env::var("WHEAT_S3_BUCKET")
        .map_err(|_| "WHEAT_S3_BUCKET must be set for --store s3-packed")?;
    let region = std::env::var("WHEAT_S3_REGION").unwrap_or_else(|_| "us-east-1".to_string());
    let access_key_id = std::env::var("WHEAT_S3_ACCESS_KEY_ID")
        .map_err(|_| "WHEAT_S3_ACCESS_KEY_ID must be set for --store s3-packed")?;
    let secret_access_key = std::env::var("WHEAT_S3_SECRET_ACCESS_KEY")
        .map_err(|_| "WHEAT_S3_SECRET_ACCESS_KEY must be set for --store s3-packed")?;
    let prefix = std::env::var("WHEAT_S3_PREFIX").unwrap_or_else(|_| "wheat".to_string());

    Ok(wheat_store::RemotePackedStoreConfig {
        s3: wheat_store::S3ObjectStoreConfig {
            endpoint: endpoint.clone(),
            bucket,
            region,
            access_key_id,
            secret_access_key,
            prefix,
            allow_http: endpoint.starts_with("http://"),
        },
        segment_cache_bytes: None,
    })
}
