//! Runs the whole `wheat-quick` suite at smoke size through the real binary, so every
//! case keeps working between real benchmark runs.
//!
//! Needs the `wheat` binary next to `wheat-bench` in the target directory. `just test`
//! builds every workspace binary; on its own, run
//! `cargo build -p wheat-cli --bin wheat` first.
//!
//! The cases that build histories sync at every publication, so their smoke sizes must
//! stay small enough for an ordinary disk. The suite runs as several tests, each with a
//! group of cases, so nextest's five-minute limit on a test catches a case that hangs
//! rather than a slow disk. The groups may run at the same time: each has a scratch
//! directory of its own, every case is a process of its own that keeps its stores and
//! configuration there, and every server listens on a port the system picks.
#![cfg(target_os = "linux")]

use std::{collections::BTreeMap, path::Path, process::Command};

use wheat_bench::{
    quick::{CASES, PROFILE},
    report::ProfileReportV1,
    scratch_root,
};

/// Makes one test per group, and [`GROUPS`] from the same list, so that no group is
/// without its test.
macro_rules! smoke_groups {
    ($($group:ident: [$($case:literal),+ $(,)?],)+) => {
        const GROUPS: &[(&str, &[&str])] = &[$((stringify!($group), &[$($case),+])),+];

        $(
            #[test]
            fn $group() {
                run_at_smoke_size(&[$($case),+]);
            }
        )+
    };
}

smoke_groups! {
    validation_cases_run: [
        "deep_stack",
        "add_scale",
        "transition_validate",
        "revision_merge",
        "bootstrap_validate",
        "label_frontiers",
    ],
    store_cases_run: [
        "packed_publication_validate",
        "packed_append",
        "content_repack_plan",
        "packed_open",
        "content_large_blob",
        "large_file",
        "sharded_manifest",
        "checkpoint_stack",
        "snapshot_export",
        "repository_copy",
        "content_gc",
        "state_scan",
    ],
    // Alone, because each takes as long as a whole group.
    increment_validation_runs: ["increment_validate"],
    structure_collection_runs: ["structure_gc"],
    git_cases_run: [
        "large_file_git",
        "git_export_notes",
        "git_pull_incremental",
        "import_resume_wide",
        "import_finalize",
        "import_lfs",
        "submodule_stage",
    ],
    client_cases_run: [
        "materialize_wide",
        "status_scale",
        "client_history",
        "browse_history",
        "path_history",
        "blame",
        "conflicts",
    ],
    transfer_cases_run: [
        "publish_content",
        "fetch_incremental",
        "network_export",
        "network_import",
        "network_publish",
        "publish_contention",
        "remote_latency",
        "head_receipts",
        "label_move",
    ],
    server_cases_run: ["fork_network", "server_stage", "mirror", "server_restore"],
}

/// Measurements that must be in the report, besides each case's totals.
const EXPECTED: &[&str] = &[
    "deep_stack.fitting_overhead",
    "deep_stack.moving_overhead",
    "add_scale.validate.wall",
    "transition_validate.transition_share",
    "packed_append.n32.objects_per_second",
    "packed_publication_validate.n65.validate.wall",
    "content_repack_plan.prepare.peak_rss",
    "sharded_manifest.index_and_one_shard.wall",
    "publish_content.publish_server.peak_rss",
    "publish_content.clone.peak_rss",
    "import_resume_wide.resume.wall",
];

/// The case that reports the measurement `name`.
fn case_of(name: &str) -> &str {
    name.split_once('.').unwrap().0
}

#[test]
fn every_case_is_in_exactly_one_group() {
    let mut groups_of: BTreeMap<&str, Vec<&str>> =
        CASES.iter().map(|case| (*case, Vec::new())).collect();
    for (group, cases) in GROUPS {
        for case in *cases {
            groups_of
                .get_mut(case)
                .unwrap_or_else(|| panic!("{group} names {case}, which is not a case"))
                .push(group);
        }
    }
    for (case, groups) in groups_of {
        assert_eq!(
            groups.len(),
            1,
            "{case} must be in exactly one group of this file, and is in {groups:?}"
        );
    }
    for name in EXPECTED {
        assert!(
            CASES.contains(&case_of(name)),
            "no case would report {name}"
        );
    }
}

/// Runs `cases` in one `wheat-bench quick` at smoke size and checks its report.
fn run_at_smoke_size(cases: &[&str]) {
    let bench = Path::new(env!("CARGO_BIN_EXE_wheat-bench"));
    let wheat = bench.with_file_name("wheat");
    assert!(
        wheat.is_file(),
        "no wheat binary at {}; build it with `cargo build -p wheat-cli --bin wheat`",
        wheat.display()
    );
    let directory = tempfile::tempdir_in(scratch_root().unwrap()).unwrap();
    let report_path = directory.path().join("profile.json");

    let output = Command::new(bench)
        .args(["quick", "--scale", "smoke", "--no-save", "--output"])
        .arg(&report_path)
        .args(cases.iter().flat_map(|case| ["--case", case]))
        .env("WHEAT_BENCH_SCRATCH_ROOT", directory.path())
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wheat-bench failed with {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let report: ProfileReportV1 =
        serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
    let measurements = report.check().unwrap();
    assert_eq!(report.profile, PROFILE);
    assert_eq!(report.workload.parameters["scale"], "smoke");
    assert_eq!(measurements["suite.case_failures"].value, 0.0);
    assert_eq!(measurements["suite.cases"].value, cases.len() as f64);
    // At smoke size only the suite rule is checked.
    assert_eq!(report.contract.rules.len(), 1);
    if cases.contains(&"packed_publication_validate") {
        assert_eq!(
            report.workload.parameters["packed_publication_validate"]["records"],
            serde_json::json!([65])
        );
        assert_eq!(
            measurements["packed_publication_validate.n65.validate.content_reads"].value,
            65.0
        );
        assert_eq!(
            measurements["packed_publication_validate.n65.validate.locator_recounts"].value,
            0.0
        );
    }

    let mut expected = vec!["run.total_time", "process.peak_rss"];
    expected.extend(
        EXPECTED
            .iter()
            .filter(|name| cases.contains(&case_of(name))),
    );
    let totals = cases
        .iter()
        .flat_map(|case| {
            [
                format!("{case}.total.wall"),
                format!("{case}.total.peak_rss"),
            ]
        })
        .collect::<Vec<_>>();
    expected.extend(totals.iter().map(String::as_str));
    for name in expected {
        assert!(measurements.contains_key(name), "missing {name}");
    }
    for case in cases {
        assert!(
            report.workload.parameters.contains_key(*case),
            "missing parameters for {case}"
        );
        // The case's whole-process peak covers the phase peaks inside it.
        let total = measurements[format!("{case}.total.peak_rss").as_str()].value;
        for measurement in &report.measurements {
            if measurement.name.starts_with(&format!("{case}."))
                && measurement.name.ends_with(".peak_rss")
            {
                assert!(
                    measurement.value <= total,
                    "{} exceeds the case peak",
                    measurement.name
                );
            }
        }
    }
}
