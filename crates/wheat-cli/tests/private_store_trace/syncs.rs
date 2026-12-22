//! Sync syscall evidence, separate from the existing namespace gate. A target
//! is an strace -yy descriptor annotation, not proof of the target's volume.

use std::path::PathBuf;

use super::{descriptor_path, split_args};

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct SyncCall {
    pub task: u32,
    pub kind: &'static str,
    pub target: Option<PathBuf>,
    pub success: bool,
}

pub(super) fn parse(
    task: u32,
    call: &str,
    arguments: &str,
    result: &str,
) -> Result<Option<SyncCall>, String> {
    let kind = match call {
        "fsync" => "fsync",
        "fdatasync" => "fdatasync",
        "syncfs" => "syncfs",
        "fcntl" if split_args(arguments)?.get(1) == Some(&"F_FULLFSYNC") => "F_FULLFSYNC",
        _ => return Ok(None),
    };
    let args = split_args(arguments)?;
    let descriptor = args.first().ok_or("sync call missing descriptor")?;
    Ok(Some(SyncCall {
        task,
        kind,
        target: descriptor_path(descriptor)?,
        success: result.split_ascii_whitespace().next() == Some("0"),
    }))
}

#[test]
fn sync_evidence_keeps_order_targets_and_returned_errors_without_changing_path_gate() {
    let report = super::audit_with_git(
        concat!(
            "1 fsync(7</pool/stor\\141ge>) = 0\n",
            "1 fdatasync(8</pool/progress>) = -1 EIO (Input/output error)\n",
            "2 fcntl(7</pool/head>, F_FULLFSYNC) = 0\n",
            "1 syncfs(7</pool/storage>) = 0\n",
            "1 fsync(99) = -1 EBADF (Bad file descriptor)\n",
        ),
        &[std::path::Path::new("/pool")],
        "sync-test",
        std::path::Path::new("/"),
        None,
    )
    .unwrap();
    assert!(report.findings.is_empty());
    let actual: Vec<_> = report
        .syncs
        .iter()
        .map(|sync| {
            (
                sync.task,
                sync.kind,
                sync.target.as_deref().and_then(std::path::Path::to_str),
                sync.success,
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            (1, "fsync", Some("/pool/storage"), true),
            (1, "fdatasync", Some("/pool/progress"), false),
            (2, "F_FULLFSYNC", Some("/pool/head"), true),
            (1, "syncfs", Some("/pool/storage"), true),
            (1, "fsync", None, false),
        ]
    );
}
