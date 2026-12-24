//! Native execution of the `network_export` / `network_import` fixture.
//! The external runner handles provenance and the separate diagnostic pass.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {
    eprintln!("network_transfer requires Linux or macOS");
    std::process::exit(2);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../src/quick/history.rs"]
#[allow(dead_code)] // The portable example only needs the shared fixture's helpers.
mod history;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../src/network_transfer_fixture.rs"]
mod network_transfer_fixture;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> anyhow::Result<()> {
    use std::path::PathBuf;

    use anyhow::ensure;
    use clap::{Parser, ValueEnum};

    #[derive(Clone, ValueEnum)]
    enum Action {
        Seed,
        Export,
        Import,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(value_enum)]
        action: Action,
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        changes: usize,
    }

    let args = Args::parse();
    ensure!(
        matches!(args.changes, 30 | 10_000),
        "unsupported fixture size"
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let output = args.output.as_deref();
    ensure!(
        matches!(args.action, Action::Seed) == output.is_none(),
        "--output is required for export/import and not allowed for seed"
    );
    runtime.block_on(async {
        match args.action {
            Action::Seed => {
                let built =
                    network_transfer_fixture::build_network(&args.input, args.changes).await?;
                ensure!(
                    built.repositories.locate("owner/repo")? == Some(built.location),
                    "seeded repository is not published"
                );
                Ok(())
            }
            Action::Export => {
                transfer::export(&args.input, output.expect("validated above"), args.changes).await
            }
            Action::Import => {
                transfer::import(&args.input, output.expect("validated above"), args.changes).await
            }
        }
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod transfer {
    use std::{fs, mem::MaybeUninit, path::Path, time::Instant};

    use anyhow::{Context, Result, ensure};
    use serde_json::json;
    use wheat_core::{BundleManifestRecord, ContentId};
    use wheat_store::{
        PackedObjectStore, RepositoriesDirectory, read_bundle_content_chunk, read_bundle_manifest,
    };

    /// No collector is loaded in timing runs. The marker gates only the I/O
    /// collector; diagnostic elapsed and RSS are not comparison evidence.
    fn diagnostic_marker(symbol: &std::ffi::CStr) -> Result<()> {
        if std::env::var_os("WHEAT_TRANSFER_DIAGNOSTICS").is_some() {
            // SAFETY: this runner's native library exports both symbols as
            // extern C void(void); RTLD_DEFAULT keeps it loaded for the process.
            unsafe {
                let marker = libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr());
                ensure!(
                    !marker.is_null(),
                    "diagnostic collector not loaded: {symbol:?}"
                );
                let marker: unsafe extern "C" fn() = std::mem::transmute(marker);
                marker();
            }
        }
        Ok(())
    }

    fn peak_rss_bytes() -> Result<u64> {
        let mut usage = MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: getrusage initializes the provided buffer on success.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let rss = u64::try_from(unsafe { usage.assume_init() }.ru_maxrss)?;
        #[cfg(target_os = "linux")]
        let rss = rss * 1024;
        Ok(rss)
    }

    fn verify_manifest(manifest: &BundleManifestRecord, changes: usize) -> Result<()> {
        ensure!(
            manifest.repositories.len() == 2,
            "expected a repository and its fork"
        );
        ensure!(
            manifest.content_count == u64::try_from(changes)?,
            "wrong blob count"
        );
        ensure!(
            manifest.files.iter().all(|file| !file
                .path
                .split('/')
                .any(|name| { name.starts_with("catalog-locator.sqlite3") })),
            "wire structure includes a locator or sidecar"
        );
        Ok(())
    }

    pub(super) async fn export(source: &Path, bundle: &Path, changes: usize) -> Result<()> {
        let source = RepositoriesDirectory::new(source);
        let network = source
            .locate("owner/repo")?
            .context("fixture has no owner/repo")?
            .network;
        let store = PackedObjectStore::open(source.network(network).storage())?;
        let held = store.content_store();
        diagnostic_marker(c"wheat_transfer_begin")?;
        let started = Instant::now();
        let export = source.export_network(network, bundle)?;
        let copy = started.elapsed();
        let manifest = export.finish(&held).await?;
        let elapsed = started.elapsed();
        diagnostic_marker(c"wheat_transfer_end")?;
        let rss = peak_rss_bytes()?;
        drop(held);
        store.close()?;

        ensure!(
            read_bundle_manifest(bundle)? == manifest,
            "manifest changed on disk"
        );
        verify_manifest(&manifest, changes)?;
        println!(
            "{}",
            json!({
                "elapsed_ns": elapsed.as_nanos(), "copy_ns": copy.as_nanos(), "peak_rss_bytes": rss,
                "changes": changes, "content_count": manifest.content_count,
                "content_bytes": manifest.content_bytes, "structure_files": manifest.files.len(),
            })
        );
        Ok(())
    }

    pub(super) async fn import(bundle: &Path, destination: &Path, changes: usize) -> Result<()> {
        let manifest = read_bundle_manifest(bundle)?;
        verify_manifest(&manifest, changes)?;
        let repositories = manifest
            .repositories
            .iter()
            .copied()
            .zip(["target/one".to_owned(), "target/two".to_owned()])
            .collect::<Vec<_>>();
        let target = RepositoriesDirectory::new(destination);
        fs::create_dir(target.root())?;
        let store = target.initialize_content()?;
        let held = store.content_store();
        diagnostic_marker(c"wheat_transfer_begin")?;
        let started = Instant::now();
        let imported = target.import_network(bundle, &repositories, &held).await?;
        let elapsed = started.elapsed();
        diagnostic_marker(c"wheat_transfer_end")?;
        let rss = peak_rss_bytes()?;

        ensure!(
            !imported.resumed && imported.network == manifest.network,
            "not a fresh import"
        );
        for (repository, name) in &repositories {
            let located = target
                .locate(name)?
                .context("missing imported repository")?;
            ensure!(
                located.network == manifest.network && located.repository == *repository,
                "wrong imported repository"
            );
        }
        for index in 0..manifest.content_chunks.len() {
            let ids = read_bundle_content_chunk(bundle, &manifest, index)?
                .into_iter()
                .map(|entry| ContentId::from_digest(entry.id))
                .collect::<Vec<_>>();
            ensure!(
                held.observe().existing_ids(&ids)?.len() == ids.len(),
                "missing imported content"
            );
        }
        drop(held);
        store.close()?;
        println!(
            "{}",
            json!({
                "elapsed_ns": elapsed.as_nanos(), "peak_rss_bytes": rss,
                "changes": changes, "content_count": manifest.content_count,
                "content_bytes": manifest.content_bytes, "structure_files": manifest.files.len(),
            })
        );
        Ok(())
    }
}
