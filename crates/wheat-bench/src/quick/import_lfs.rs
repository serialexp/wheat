//! A staged Git import expanding Git LFS pointers.
//!
//! The history's pointers name one `large_mib` MiB object and `small` 4 KiB ones,
//! kept as files in a local LFS store the resolver streams from. A second commit
//! names every object again at a new path, and a third changes an ordinary file.
//! The import must stream each object once, whatever number of paths and commits
//! name it, and must not hold the large one whole: its peak stays far below the
//! object's size.

use std::{
    fs,
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use wheat_core::ContentId;
use wheat_git::{
    StageImportOptions,
    lfs::{BlobResolver, BlobResolverError, LfsRequest, ResolvedBlob},
    stage_import,
};

use super::{
    CaseContext, CaseOutput, Recorder, git::git, history::Scratch,
    publish_content::write_noise_into,
};
use crate::measure::PhasePeak;

pub(crate) const NAME: &str = "import_lfs";
const MIB: usize = 1024 * 1024;
const SMALL_BYTES: usize = 4 * 1024;
/// Budget for the staging's peak at full scale (a 1 GiB object). Two chunks being
/// written, the reader's scratch, Git's object caches and the stores' buffers come to
/// tens of MiB; holding the object whole would be over a GiB.
const STAGE_PEAK_BUDGET_BYTES: f64 = 192.0 * MIB as f64;
/// Stop instead of looping forever if staging makes no progress.
const MAX_STAGE_CALLS: usize = 16;

pub(crate) fn run(context: &CaseContext) -> Result<CaseOutput> {
    let large_mib = context.scale.pick(1024, 24);
    let small = context.scale.pick(2_000, 20);
    let mut recorder = Recorder::new(NAME);
    recorder.parameter("large_mib", large_mib);
    recorder.parameter("small", small);

    let started = Instant::now();
    let store = LfsStore::new(context.scratch.join("lfs"))?;
    let large = store.add(0, large_mib * MIB)?;
    let mut objects = vec![large.clone()];
    for index in 0..small {
        objects.push(store.add(index + 1, SMALL_BYTES)?);
    }
    let total_bytes = objects.iter().map(|object| object.size).sum::<u64>();
    let git_root = context.scratch.join("git");
    build_git_history(&git_root, &objects)?;
    recorder.wall("fixture", started.elapsed().as_secs_f64());

    let scratch = Scratch::create(&context.scratch.join("wheat"))?;
    let journal = context.scratch.join("import.sqlite");
    let options = StageImportOptions {
        blob_resolver: Some(&store),
        ..StageImportOptions::default()
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let mut peak = PhasePeak::start()?;
    let started = Instant::now();
    runtime.block_on(async {
        for _ in 0..MAX_STAGE_CALLS {
            let progress = stage_import(
                &git_root,
                &journal,
                &scratch.objects,
                &scratch.content,
                None,
                &options,
            )
            .await?;
            if progress.complete {
                return Ok(());
            }
        }
        anyhow::bail!("the import never finished staging")
    })?;
    recorder.wall("stage", started.elapsed().as_secs_f64());
    recorder.peak_rss("stage", peak.take()?);
    ensure!(
        scratch.content.observe().observed_contains(large.content),
        "the large object was not stored as itself"
    );

    let resolves = store.resolves.load(Ordering::Relaxed);
    let served = store.served.load(Ordering::Relaxed);
    recorder.value("stage.resolves", resolves as f64, "count");
    recorder.value("stage.bytes_served", served as f64, "bytes");
    // Each object once, though two commits name it at two paths.
    recorder.at_most("stage.resolves", objects.len() as f64, "count");
    recorder.at_most("stage.bytes_served", total_bytes as f64, "bytes");
    recorder.at_most("stage.peak_rss", STAGE_PEAK_BUDGET_BYTES, "bytes");
    Ok(recorder.finish())
}

/// One object in the store, and the pointer naming it.
#[derive(Clone)]
struct Object {
    oid: [u8; 32],
    size: u64,
    content: ContentId,
}

impl Object {
    fn pointer(&self) -> String {
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
            hex::encode(self.oid),
            self.size
        )
    }
}

/// A local Git LFS store: each object a file named by its SHA-256.
struct LfsStore {
    root: PathBuf,
    resolves: AtomicU64,
    served: std::sync::Arc<AtomicU64>,
}

impl LfsStore {
    fn new(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            resolves: AtomicU64::new(0),
            served: std::sync::Arc::default(),
        })
    }

    /// Writes `size` bytes of noise for `seed`, then names the file by its digest.
    fn add(&self, seed: usize, size: usize) -> Result<Object> {
        let staging = self.root.join("incoming");
        let mut file = BufWriter::new(fs::File::create(&staging)?);
        write_noise_into(&mut file, seed, size)?;
        file.flush()?;
        drop(file);
        let mut sha256 = Sha256::new();
        let mut content = ContentId::hasher();
        let mut reader = fs::File::open(&staging)?;
        let mut buffer = vec![0; MIB];
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            sha256.update(&buffer[..count]);
            content.update(&buffer[..count]);
        }
        let oid: [u8; 32] = sha256.finalize().into();
        fs::rename(&staging, self.root.join(hex::encode(oid)))?;
        Ok(Object {
            oid,
            size: size as u64,
            content: ContentId::from_digest(*content.finalize().as_bytes()),
        })
    }
}

impl BlobResolver for LfsStore {
    fn resolve<'r>(
        &'r self,
        request: &LfsRequest<'_>,
    ) -> Result<ResolvedBlob<'r>, BlobResolverError> {
        self.resolves.fetch_add(1, Ordering::Relaxed);
        match fs::File::open(self.root.join(request.pointer.oid_hex())) {
            Ok(file) => Ok(ResolvedBlob::Stream(Box::new(Counted {
                inner: file,
                served: &self.served,
            }))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ResolvedBlob::Missing),
            Err(error) => Err(error.into()),
        }
    }
}

/// Counts the bytes the import reads from the store.
struct Counted<'a> {
    inner: fs::File,
    served: &'a AtomicU64,
}

impl Read for Counted<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.served.fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }
}

/// A commit with a pointer to every object, one naming each again at a new path,
/// and one changing an ordinary file.
fn build_git_history(root: &Path, objects: &[Object]) -> Result<()> {
    fs::create_dir_all(root.join("assets"))?;
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join("README"), "pointers\n")?;
    for (index, object) in objects.iter().enumerate() {
        fs::write(
            root.join(format!("assets/{index:05}.bin")),
            object.pointer(),
        )?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", "add objects"])?;
    fs::create_dir_all(root.join("copies"))?;
    for (index, object) in objects.iter().enumerate() {
        fs::write(
            root.join(format!("copies/{index:05}.bin")),
            object.pointer(),
        )?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", "name every object again"])?;
    fs::write(root.join("README"), "pointers, twice\n")?;
    git(root, &["commit", "-q", "-a", "-m", "edit the readme"])?;
    Ok(())
}
