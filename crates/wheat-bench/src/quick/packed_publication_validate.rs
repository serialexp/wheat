use anyhow::Result;

use super::{CaseContext, CaseOutput, Recorder};

#[path = "../packed_publication_fixture.rs"]
mod fixture;

pub(crate) const NAME: &str = "packed_publication_validate";

pub(crate) fn run(context: &CaseContext) -> Result<CaseOutput> {
    let sizes = context.scale.pick(fixture::FULL, fixture::SMOKE);
    let mut recorder = Recorder::new(NAME);
    recorder.parameter("records", sizes);
    recorder.parameter("record_bytes", fixture::RECORD_BYTES);
    for sample in fixture::run(&context.scratch, sizes)? {
        let step = format!("n{}.validate", sample.records);
        recorder.wall(&step, sample.wall_seconds);
        for metric in sample.metrics {
            let name = format!("{step}.{}", metric.name);
            recorder.value(&name, metric.value as f64, metric.unit);
            if let Some(limit) = metric.at_most {
                recorder.at_most(&name, limit as f64, metric.unit);
            }
        }
    }
    Ok(recorder.finish())
}
