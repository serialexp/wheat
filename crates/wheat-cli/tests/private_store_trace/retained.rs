//! Fixture metadata and opt-in, offline replay of raw captures. This never runs
//! a traced operation and does not inspect the original fixture's filesystem.
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    Handoff,
    checker::{self, Namespace, Report},
};

#[derive(Serialize)]
pub(super) struct Capture<'a> {
    pub(super) operation: &'a str,
    pub(super) cwd: &'a Path,
    pub(super) roots: &'a [&'a Path],
    pub(super) handoff: Option<&'a Handoff>,
    pub(super) links: &'a [(&'a Path, &'a Path)],
}

#[derive(Deserialize)]
struct Retained {
    operation: String,
    cwd: PathBuf,
    roots: Vec<PathBuf>,
    // Old captures lack the exact fixture handoff. Replay these as evidence,
    // without granting them Git subprocess exceptions.
    handoff: Option<Handoff>,
    links: Vec<(PathBuf, PathBuf)>,
}

pub(super) fn print_reviewed(operation: &str, report: &Report) {
    if !report.syncs.is_empty() {
        let mut counts = std::collections::BTreeMap::new();
        for sync in &report.syncs {
            *counts.entry((sync.kind, sync.success)).or_insert(0_usize) += 1;
        }
        eprintln!("{operation}: sync syscall counts (kind, success): {counts:?}");
    }
    eprintln!(
        "{operation}: {} Git checkout, {} Git projection, {} SQLite VFS, {} unclassified operands",
        report.checkout_handoffs.len(),
        report.projection_handoffs.len(),
        report.sqlite_handoffs.len(),
        report.findings.len(),
    );
    for operand in report
        .checkout_handoffs
        .iter()
        .chain(&report.projection_handoffs)
        .chain(&report.sqlite_handoffs)
    {
        eprintln!("reviewed {operand}");
    }
}

fn replay(path: &Path) -> Result<Vec<String>> {
    let metadata: Retained =
        serde_json::from_slice(&fs::read(path.with_extension("fixture.json"))?)?;
    let trace = fs::read_to_string(path)?;
    ensure!(!trace.trim().is_empty(), "retained trace is empty");
    let roots: Vec<_> = metadata.roots.iter().map(PathBuf::as_path).collect();
    let report = checker::audit_with_namespace(
        &trace,
        &roots,
        &metadata.operation,
        &metadata.cwd,
        metadata.handoff.as_ref(),
        Namespace::from_links(metadata.links),
    )
    .map_err(anyhow::Error::msg)?;
    print_reviewed(&metadata.operation, &report);
    Ok(report.findings)
}

/// Run through nextest with `--run-ignored only -E 'test(replays_retained_private_store_traces)'`.
/// WHEAT_PRIVATE_STORE_TRACE_REPLAY may name one .strace file or a directory of pairs.
#[test]
#[ignore = "requires retained Linux strace captures; see WHEAT_PRIVATE_STORE_TRACE_REPLAY"]
fn replays_retained_private_store_traces() -> Result<()> {
    let path: PathBuf = std::env::var_os("WHEAT_PRIVATE_STORE_TRACE_REPLAY")
        .context("set WHEAT_PRIVATE_STORE_TRACE_REPLAY to the retained trace or directory")?
        .into();
    let mut paths = if path.is_dir() {
        fs::read_dir(&path)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "strace"))
            .collect::<Vec<_>>()
    } else {
        vec![path]
    };
    ensure!(!paths.is_empty(), "no retained traces to replay");
    paths.sort_unstable();
    let mut findings = 0;
    let mut errors = Vec::new();
    for path in paths {
        match replay(&path) {
            Ok(operands) => {
                findings += operands.len();
                for operand in operands {
                    eprintln!("unclassified {operand}");
                }
            }
            Err(error) => errors.push(format!("{}: {error:#}", path.display())),
        }
    }
    ensure!(
        errors.is_empty() && findings == 0,
        "replay found {findings} unclassified operands and {} errors:\n{}",
        errors.len(),
        errors.join("\n")
    );
    Ok(())
}

#[test]
fn private_store_trace_replay_reconstructs_capture_metadata_without_original_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("status.strace");
    let sandbox = dir.path().join("missing-sandbox");
    let private = sandbox.join(".wheat");
    let links = [(sandbox.join("alias"), private.clone())];
    fs::write(
        &trace,
        r#"1 unlink("alias/record") = -1 ENOENT (No such file or directory)"#,
    )
    .unwrap();
    fs::write(
        trace.with_extension("fixture.json"),
        serde_json::to_vec(&Capture {
            operation: "status",
            cwd: &sandbox,
            roots: &[&private],
            handoff: None,
            links: &[(&links[0].0, &links[0].1)],
        })
        .unwrap(),
    )
    .unwrap();
    let findings = replay(&trace).unwrap();
    assert_eq!(findings.len(), 1);
    assert!(findings[0].contains(private.join("record").to_str().unwrap()));
}
