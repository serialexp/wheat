//! Measures complete checked publication validation of one base view with one
//! ordinary, distinct whole record per file. No deltas, manifests, or history.
//! Shared by the Linux quick profile and the native APFS example.

use std::{path::Path, time::Instant};

use anyhow::{Context, Result, ensure};
use wheat_core::{
    FileKind, FileValue, Repository, RepositoryEnvelopeId, RepositoryStateId, Tree,
    VerifiedContent, ViewLabelManifestRecord,
};
use wheat_store::{
    ContentStore, LocalPublicationStore, PackedObjectStore, RepositoryPublisher, RepositoryReader,
};

// Each size has one record in the final 32-key validation batch.
pub(crate) const SMOKE: &[usize] = &[65];
pub(crate) const FULL: &[usize] = &[4_097, 32_769];
pub(crate) const RECORD_BYTES: usize = size_of::<u64>();

pub(crate) struct Metric {
    pub(crate) name: &'static str,
    pub(crate) value: u64,
    pub(crate) unit: &'static str,
    pub(crate) at_most: Option<u64>,
}

pub(crate) struct Sample {
    pub(crate) records: usize,
    pub(crate) wall_seconds: f64,
    pub(crate) metrics: [Metric; 5],
}

pub(crate) fn run(root: &Path, sizes: &[usize]) -> Result<Vec<Sample>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut samples = Vec::with_capacity(sizes.len());
        for &records in sizes {
            let scratch = tempfile::tempdir_in(root)?;
            samples.push(measure(scratch.path(), records).await?);
        }
        Ok(samples)
    })
}

async fn measure(root: &Path, records: usize) -> Result<Sample> {
    let (objects, trace) = PackedObjectStore::create_traced(root.join("storage"))?;
    let content = objects.content_store();
    let (envelope, state) = seed(root, &objects, &content, records).await?;
    let stored = objects.stored_bytes()?;
    ensure!(
        stored.loose_content == 0 && stored.content_generation == 0,
        "fixture content must live in indexed segments"
    );

    // Use the fixture's open store; this is a warm validation, not a store-open benchmark.
    let reader = RepositoryReader::new(&objects, &content);
    let before = trace
        .snapshot()
        .context("packed trace closed before validation")?;
    let started = Instant::now();
    let result = reader
        .validate_envelope_for_publication(envelope, |_| {})
        .await?;
    let wall_seconds = started.elapsed().as_secs_f64();
    let after = trace
        .snapshot()
        .context("packed trace closed after validation")?;
    ensure!(result.state == state, "validated a different fixture state");
    let content_reads = after.content_gets - before.content_gets;
    let locator_hits = after.catalog_locator_hits - before.catalog_locator_hits;
    ensure!(
        content_reads >= records as u64 && locator_hits >= records as u64,
        "expected at least {records} indexed content reads, got {content_reads} content reads and {locator_hits} locator hits"
    );
    drop(content);
    objects.close()?;

    Ok(Sample {
        records,
        wall_seconds,
        metrics: [
            Metric {
                name: "content_reads",
                value: content_reads,
                unit: "count",
                at_most: Some(records as u64),
            },
            // Payload bytes returned by the packed reader, not kernel I/O bytes.
            Metric {
                name: "content_read_bytes",
                value: after.content_get_bytes - before.content_get_bytes,
                unit: "bytes",
                at_most: Some((records * RECORD_BYTES) as u64),
            },
            // These catalog counters include envelope and structural metadata too.
            Metric {
                name: "catalog_lookups",
                value: after.catalog_gets - before.catalog_gets,
                unit: "count",
                at_most: None,
            },
            Metric {
                name: "catalog_locator_hits",
                value: locator_hits,
                unit: "count",
                at_most: None,
            },
            // Admission calls themselves are counted by the store's test-only regression.
            Metric {
                name: "locator_recounts",
                value: after.locator_recounts - before.locator_recounts,
                unit: "count",
                at_most: Some(0),
            },
        ],
    })
}

async fn seed(
    root: &Path,
    objects: &PackedObjectStore,
    content: &ContentStore,
    records: usize,
) -> Result<(RepositoryEnvelopeId, RepositoryStateId)> {
    // Flat backing bytes and borrowed verified values: no heap allocation per payload.
    let payloads: Vec<_> = (0..records as u64).map(u64::to_le_bytes).collect();
    let batch: Vec<_> = payloads
        .iter()
        .map(|bytes| VerifiedContent::new(bytes.as_slice()))
        .collect();
    content.put_many(&batch, 1)?;
    let tree: Tree = batch
        .iter()
        .enumerate()
        .map(|(index, value)| {
            (
                format!("file-{index:04x}"),
                FileValue {
                    content: value.id(),
                    kind: FileKind::Regular,
                },
            )
        })
        .collect();
    let heads = LocalPublicationStore::new(root.join("head"));
    let publisher = RepositoryPublisher::new(objects, content, &heads);
    let closure = publisher.prepare(&Repository::new(tree)).await?;
    ensure!(
        closure.required_content.len() == records,
        "fixture must retain one whole record per file"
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
