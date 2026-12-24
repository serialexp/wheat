//! Complete checked publication of one large, directly chunked, loose root.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use tracing::{Subscriber, span::Id};
use tracing_subscriber::{Layer, filter::filter_fn, layer::Context as LayerContext, prelude::*};
use wheat_core::{
    ContentChunkManifestRecord, ContentChunkRecord, ContentId, ContentManifestEntries, FileKind,
    FileValue, MIN_CONTENT_CHUNK_BYTES, Repository, RepositoryEnvelopeId, RepositoryStateId, Tree,
    VerifiedContent, ViewLabelManifestRecord,
};
use wheat_store::{
    ContentStore, LocalPublicationStore, PackedObjectStore, RepositoryPublisher, RepositoryReader,
    RepositoryStage,
};

const CHUNKS: usize = 256;
const CHUNK_BYTES: usize = MIN_CONTENT_CHUNK_BYTES as usize;
const LOGICAL_BYTES: usize = CHUNKS * CHUNK_BYTES;
const MAX_LOOSE_BYTES: u64 = 1 << 20;

pub(super) fn run(root: &Path) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (objects, trace) = PackedObjectStore::create_traced(root.join("storage"))?;
    let content = objects.content_store();
    let (envelope, state) = runtime.block_on(seed(root, &objects, &content))?;
    let stored = objects.stored_bytes()?;
    ensure!(
        (1..=MAX_LOOSE_BYTES).contains(&stored.loose_content) && stored.content_generation == 0,
        "expected a compact loose fixture, got {} loose and {} generation bytes",
        stored.loose_content,
        stored.content_generation
    );

    let reader = RepositoryReader::new(&objects, &content);
    let before = trace
        .snapshot()
        .context("packed trace closed before validation")?;
    let holds = Arc::new(Mutex::new(Holds::default()));
    let subscriber = tracing_subscriber::registry().with(
        CatalogHold(Arc::clone(&holds)).with_filter(filter_fn(|metadata| {
            metadata.is_span()
                && metadata.target().starts_with("wheat_store::")
                && metadata.name() == "publication_catalog_exclusive"
        })),
    );
    // Scope tracing to validation only; fixture setup also uses checked catalog reads.
    let (checked, wall) = tracing::subscriber::with_default(subscriber, || {
        let started = Instant::now();
        let checked = runtime.block_on(reader.validate_envelope_for_publication(envelope, |_| {}));
        (checked, started.elapsed())
    });
    ensure!(
        checked?.state == state,
        "validated a different fixture state"
    );
    let after = trace
        .snapshot()
        .context("packed trace closed after validation")?;
    let reads = after.content_gets - before.content_gets;
    ensure!(
        reads == (CHUNKS + 1) as u64,
        "expected one root read and {CHUNKS} chunk reads, got {reads} reads"
    );
    let recounts = after.locator_recounts - before.locator_recounts;
    ensure!(
        recounts == 0,
        "expected no locator recounts, got {recounts}"
    );
    let (hold_count, max_hold) = {
        let holds = holds.lock().expect("catalog span recorder poisoned");
        (holds.count, holds.max)
    };
    ensure!(
        hold_count > 0,
        "no publication_catalog_exclusive spans recorded"
    );
    drop(content);
    objects.close()?;

    println!("logical_bytes\tchunks\tchunk_bytes\tmeasurement\tvalue\tunit");
    println!(
        "{LOGICAL_BYTES}\t{CHUNKS}\t{CHUNK_BYTES}\twall\t{:.9}\ts",
        wall.as_secs_f64()
    );
    for (name, value, unit) in [
        (
            "loose_content_bytes",
            u128::from(stored.loose_content),
            "bytes",
        ),
        ("content_reads", u128::from(reads), "count"),
        // Packed trace counts stored loose payloads, not logical bytes or kernel I/O.
        (
            "content_read_bytes",
            u128::from(after.content_get_bytes - before.content_get_bytes),
            "bytes",
        ),
        ("locator_recounts", u128::from(recounts), "count"),
        ("catalog_exclusive_holds", u128::from(hold_count), "count"),
        ("max_catalog_exclusive_hold", max_hold.as_nanos(), "ns"),
    ] {
        println!("{LOGICAL_BYTES}\t{CHUNKS}\t{CHUNK_BYTES}\t{name}\t{value}\t{unit}");
    }
    Ok(())
}

async fn seed(
    root: &Path,
    objects: &PackedObjectStore,
    content: &ContentStore,
) -> Result<(RepositoryEnvelopeId, RepositoryStateId)> {
    // Distinct, compressible 1 MiB chunks exercise every dependency without
    // filling the case-sensitive APFS image. Reuse 16 MiB of scratch, and hash
    // the logical root in manifest order rather than keeping it all in RAM.
    const BATCH_CHUNKS: usize = 16;
    let mut scratch = vec![0xa5; BATCH_CHUNKS * CHUNK_BYTES];
    let mut chunks = Vec::with_capacity(CHUNKS);
    let mut hasher = ContentId::hasher();
    for first in (0..CHUNKS).step_by(BATCH_CHUNKS) {
        let count = (CHUNKS - first).min(BATCH_CHUNKS);
        let batch_bytes = &mut scratch[..count * CHUNK_BYTES];
        for (offset, bytes) in batch_bytes
            .as_chunks_mut::<CHUNK_BYTES>()
            .0
            .iter_mut()
            .enumerate()
        {
            bytes[..size_of::<u64>()].copy_from_slice(&((first + offset) as u64).to_le_bytes());
        }
        hasher.update(batch_bytes);
        let batch: Vec<_> = batch_bytes
            .as_chunks::<CHUNK_BYTES>()
            .0
            .iter()
            .map(|chunk| VerifiedContent::new(chunk.as_slice()))
            .collect();
        content.put_many(&batch, 1)?;
        chunks.extend(batch.iter().map(|piece| ContentChunkRecord {
            id: piece.id(),
            length: MIN_CONTENT_CHUNK_BYTES,
        }));
    }
    drop(scratch);
    let id = ContentId::from_digest(*hasher.finalize().as_bytes());
    let manifest = ContentChunkManifestRecord {
        logical_length: LOGICAL_BYTES as u64,
        entries: ContentManifestEntries::Chunks(chunks),
    };
    manifest.validate()?;
    RepositoryStage::new(objects, 16, 16 << 20)
        .put_manifest(id, &manifest)
        .await?;
    ensure!(
        content.chunk_manifest(id)?.as_ref() == Some(&manifest),
        "fixture root did not retain its direct manifest"
    );

    let heads = LocalPublicationStore::new(root.join("head"));
    let publisher = RepositoryPublisher::new(objects, content, &heads);
    let closure = publisher
        .prepare(&Repository::new(Tree::from([(
            "large-file".into(),
            FileValue {
                content: id,
                kind: FileKind::Regular,
            },
        )])))
        .await?;
    ensure!(
        closure.required_content.len() == 1 && closure.required_content.contains(&id),
        "fixture must retain exactly the large manifest root"
    );
    let state = closure.state.id;
    let envelope = publisher
        .stage_envelope(
            state,
            &ViewLabelManifestRecord {
                labels: Default::default(),
            },
        )
        .await?;
    Ok((envelope, state))
}

#[derive(Default)]
struct Holds {
    started: Option<Instant>,
    count: u64,
    max: Duration,
}

// Only the exact lock-hold span is enabled. Validation runs on the example's
// current-thread runtime, and the measured catalog holds cannot nest.
struct CatalogHold(Arc<Mutex<Holds>>);

impl<S: Subscriber> Layer<S> for CatalogHold {
    fn on_enter(&self, _id: &Id, _context: LayerContext<'_, S>) {
        let mut holds = self.0.lock().expect("catalog span recorder poisoned");
        assert!(holds.started.replace(Instant::now()).is_none());
    }

    fn on_exit(&self, _id: &Id, _context: LayerContext<'_, S>) {
        let ended = Instant::now();
        let mut holds = self.0.lock().expect("catalog span recorder poisoned");
        let elapsed = ended - holds.started.take().expect("catalog span did not enter");
        holds.count += 1;
        holds.max = holds.max.max(elapsed);
    }
}
