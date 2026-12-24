//! Finalizing a long staged Git import.
//!
//! Finalization walks every completed commit of the journal and builds the
//! repository state's aggregates from them: the content and retained sets, the change
//! map and the view lineage. Each of these grows with the history, so all of them are
//! accumulated in a temporary on-disk database and built from it in sorted order;
//! none is held in memory. Here a history of `commits` commits, with a side branch
//! merged back every `MERGE_EVERY` commits, is staged and then finalized, and
//! finalization's own peak must stay within a budget that does not depend on the
//! history's length.
//!
//! Finalization ends by validating the envelope it built, with the store's
//! complete-state validation, and the case then runs that validation again on its own,
//! recording each phase's peak. The validation keeps what grows with the history in an
//! on-disk scratch database and reads objects through a cache of fixed size, so its
//! peak has a budget too: the larger of the two runs' peaks.
//!
//! `WHEAT_BENCH_IMPORT_COMMITS` overrides the number of commits, to measure how the
//! case scales; the results file records the number used.

use std::{fmt::Write as _, fs, time::Instant};

use anyhow::{Context as _, Result, ensure};
use wheat_git::{FinalizePhase, StageImportOptions, finalize_import_with_observer, stage_import};
use wheat_store::{LocalPublicationStore, RepositoryReader, RepositoryValidationPhase};

use super::{
    CaseContext, CaseOutput, Recorder,
    git::{fast_import, git},
    history::Scratch,
};
use crate::measure::PhasePeak;

pub(crate) const NAME: &str = "import_finalize";
const MIB: f64 = 1024.0 * 1024.0;
/// Budget for finalization's peak. The accumulator's page cache and the batched
/// object writes are 8 MiB each, and Git's object caches and the runtime come to tens
/// of MiB; what finalization keeps per commit is on disk.
const FINALIZE_PEAK_BUDGET_BYTES: f64 = 160.0 * MIB;
/// Budget for the validation's peak, the finalizing phases' resident set included: the
/// validation's object cache is 32 MiB and its scratch database's page cache 8 MiB, on
/// top of what finalization left resident.
const VALIDATE_PEAK_BUDGET_BYTES: f64 = 200.0 * MIB;
/// A side branch is merged back into `main` after this many commits.
const MERGE_EVERY: usize = 50;
/// Files the history writes, so trees stay a realistic size.
const FILES: usize = 2_000;
const FILES_PER_DIRECTORY: usize = 100;
const COMMIT_TIME: &str = "1767225600 +0000";

pub(crate) fn run(context: &CaseContext) -> Result<CaseOutput> {
    let commits = match std::env::var("WHEAT_BENCH_IMPORT_COMMITS") {
        Ok(value) => value
            .parse()
            .with_context(|| format!("WHEAT_BENCH_IMPORT_COMMITS={value:?} is not a count"))?,
        Err(_) => context.scale.pick(5_000, 300),
    };
    let mut recorder = Recorder::new(NAME);
    recorder.parameter("commits", commits);
    recorder.parameter("merge_every", MERGE_EVERY);

    let git_root = context.scratch.join("git");
    let started = Instant::now();
    fs::create_dir_all(&git_root)?;
    git(&git_root, &["init", "-q", "--bare", "-b", "main"])?;
    let stream = history_stream(commits);
    fast_import(&git_root, &stream)?;
    drop(stream);
    recorder.wall("git_fixture", started.elapsed().as_secs_f64());

    let scratch = Scratch::create(&context.scratch.join("wheat"))?;
    let journal = context.scratch.join("import.sqlite");
    let heads = LocalPublicationStore::new(context.scratch.join("repository.head"));
    let options = StageImportOptions::default();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut peak = PhasePeak::start()?;
        let started = Instant::now();
        // Each call stages a bounded batch of commits.
        let mut calls = 0;
        let progress = loop {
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
                break progress;
            }
            calls += 1;
            ensure!(calls < commits, "staging made no progress");
        };
        recorder.wall("stage", started.elapsed().as_secs_f64());
        recorder.value(
            "stage.completed_commits",
            progress.completed_commits as f64,
            "count",
        );

        recorder.peak_rss("stage", peak.take()?);
        // Each phase's own peak, so a phase that holds the history in memory shows.
        let mut phases = Vec::new();
        let mut current = None::<FinalizePhase>;
        let started = Instant::now();
        let head = finalize_import_with_observer(
            &git_root,
            &journal,
            &scratch.objects,
            &scratch.content,
            &heads,
            "refs/heads/main",
            &options,
            |phase| {
                if let Some(previous) = current.replace(phase) {
                    phases.push((previous, peak.take()));
                }
            },
        )
        .await?;
        recorder.wall("finalize", started.elapsed().as_secs_f64());
        if let Some(last) = current {
            phases.push((last, peak.take()));
        }
        // Budget the phases before the validation. A reset peak starts again from
        // the resident set, which does not shrink once the validation has grown it, so
        // the phases after it show its memory, not their own.
        let mut finalize_peak = 0.0_f64;
        let mut validate_peak = 0.0_f64;
        let mut validated = false;
        for (phase, bytes) in phases {
            let bytes = bytes?;
            if phase == FinalizePhase::PrepareEnvelopeValidation {
                validated = true;
                validate_peak = bytes;
            } else if !validated {
                finalize_peak = finalize_peak.max(bytes);
            }
            recorder.value(
                &format!("finalize.{}.peak_rss", phase.as_str()),
                bytes,
                "bytes",
            );
        }
        recorder.peak_rss("finalize", finalize_peak);

        // The same validation again, phase by phase, to show where its memory goes.
        let reader = RepositoryReader::new(&scratch.objects, &scratch.content);
        let mut phases = Vec::new();
        let mut current = None::<RepositoryValidationPhase>;
        let started = Instant::now();
        reader
            .validate_envelope_with_observer(head.envelope, |phase| {
                if let Some(previous) = current.replace(phase) {
                    phases.push((previous, peak.take()));
                }
            })
            .await?;
        recorder.wall("validate", started.elapsed().as_secs_f64());
        if let Some(last) = current {
            phases.push((last, peak.take()));
        }
        for (phase, bytes) in phases {
            let bytes = bytes?;
            validate_peak = validate_peak.max(bytes);
            recorder.value(
                &format!("validate.{}.peak_rss", phase.as_str()),
                bytes,
                "bytes",
            );
        }
        recorder.peak_rss("validate", validate_peak);
        Ok(())
    })?;
    recorder.at_most("finalize.peak_rss", FINALIZE_PEAK_BUDGET_BYTES, "bytes");
    recorder.at_most("validate.peak_rss", VALIDATE_PEAK_BUDGET_BYTES, "bytes");
    Ok(recorder.finish())
}

/// A fast-import stream of `commits` commits: mostly on `main`, each writing one
/// file, with every `MERGE_EVERY`th a commit on `side` that `main` then merges.
fn history_stream(commits: usize) -> Vec<u8> {
    let mut stream = String::new();
    let commit = |stream: &mut String, branch: &str, number: usize, extra: &str| {
        let message = format!("commit {number}");
        let file = number % FILES;
        let path = format!("src/d{:03}/f{file:05}.txt", file / FILES_PER_DIRECTORY);
        let contents = format!("file {file}\nversion {number}\n");
        write!(
            stream,
            "commit refs/heads/{branch}\nmark :{}\ncommitter Wheat Bench \
             <wheat-bench@example.invalid> {COMMIT_TIME}\ndata {}\n{message}\n{extra}\
             M 100644 inline {path}\ndata {}\n{contents}\n",
            number + 1,
            message.len(),
            contents.len()
        )
        .expect("writing to a string succeeds");
    };
    let mut number = 0;
    while number < commits {
        if number > 0 && number % MERGE_EVERY == 0 && number + 1 < commits {
            // A side commit off main's tip, then main merging it.
            commit(&mut stream, "side", number, &format!("from :{number}\n"));
            let side = number + 1;
            number += 1;
            commit(
                &mut stream,
                "main",
                number,
                &format!("from :{}\nmerge :{side}\n", number - 1),
            );
        } else {
            commit(&mut stream, "main", number, "");
        }
        number += 1;
    }
    stream.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_commits_are_merged_back_into_main() {
        let stream = String::from_utf8(history_stream(MERGE_EVERY + 3)).unwrap();
        assert_eq!(stream.matches("commit refs/heads/side").count(), 1);
        assert_eq!(stream.matches("merge :").count(), 1);
    }

    #[test]
    fn a_history_has_the_commits_asked_for() {
        let stream = String::from_utf8(history_stream(2 * MERGE_EVERY + 1)).unwrap();
        assert_eq!(
            stream.matches("commit refs/heads/").count(),
            2 * MERGE_EVERY + 1
        );
    }
}
