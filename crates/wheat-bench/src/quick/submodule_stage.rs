//! Native durability cost for a wide checkout's already-closed payload.

use anyhow::Result;

#[path = "../submodule_stage_fixture.rs"]
mod fixture;
use super::{CaseContext, CaseOutput, Recorder};

pub(super) const NAME: &str = "submodule_stage";

pub(super) fn run(context: &CaseContext) -> Result<CaseOutput> {
    let files = context.scale.pick(4096, 16);
    let mut recorder = Recorder::new(NAME);
    recorder.parameter("files", files);
    recorder.parameter("file_bytes", fixture::BYTES_PER_FILE);
    recorder.wall("batched", fixture::measure(&context.scratch, files, false)?);
    Ok(recorder.finish())
}
