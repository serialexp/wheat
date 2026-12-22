//! Native structured publication-order checks, not an admission list for the path gate.

use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context, Result, ensure};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    Open,
    Namespace,
    File,
    Directory,
    Flush,
    NativeFlush,
    Finished,
    Acknowledged,
}

#[derive(Debug)]
struct Attempt<'a> {
    site: &'a str,
    witness: (u64, u64),
    stage: Stage,
}

/// Verify each acknowledgement has a completed selected-device flush. A failed
/// operation may leave an unfinished attempt; success scenarios must additionally
/// require the acknowledgement counts declared by their fixture.
fn check_platform(trace: &str, require_native_flush: bool) -> Result<BTreeMap<&str, usize>> {
    let mut attempts = BTreeMap::new();
    let mut counts = BTreeMap::new();
    for (line_number, line) in trace.lines().enumerate() {
        let mut fields = line.split('\t');
        let mut field = || fields.next().context("missing barrier event field");
        let id = field()?.parse::<u64>()?;
        let site = field()?;
        let phase = field()?;
        let witness = (field()?.parse::<u64>()?, field()?.parse::<u64>()?);
        let directory = (field()?.parse::<u64>()?, field()?.parse::<u64>()?);
        ensure!(fields.next().is_none(), "extra barrier event field");
        if phase == "open" {
            ensure!(witness.1 != 0, "invalid witness identity for {site}");
            ensure!(
                attempts
                    .insert(
                        id,
                        Attempt {
                            site,
                            witness,
                            stage: Stage::Open
                        }
                    )
                    .is_none(),
                "duplicate barrier id {id}"
            );
            continue;
        }
        let attempt = attempts
            .get_mut(&id)
            .context("barrier event without open")?;
        ensure!(
            (attempt.site, attempt.witness) == (site, witness),
            "barrier identity changed"
        );
        attempt.stage = match (attempt.stage, phase) {
            (Stage::Open | Stage::Namespace, "mutation") => Stage::Namespace,
            (Stage::Open, "file-mutation") => Stage::File,
            // Opening and synchronizing a previously published inode is a
            // recovery retry. It need not publish the name a second time.
            (Stage::Open | Stage::Namespace | Stage::Directory, "directory-synced") => {
                ensure!(
                    directory.1 != 0 && directory.0 == witness.0,
                    "{site}: directory and witness must share a volume"
                );
                Stage::Directory
            }
            (Stage::Directory | Stage::File, "device-barrier-start") => Stage::Flush,
            (Stage::Flush, "F_FULLFSYNC") => Stage::NativeFlush,
            (Stage::Flush, "finished") if !require_native_flush => Stage::Finished,
            (Stage::NativeFlush, "finished") => Stage::Finished,
            (Stage::Finished, "acknowledgement") => {
                *counts.entry(site).or_insert(0) += 1;
                Stage::Acknowledged
            }
            (from, _) => {
                anyhow::bail!("{site}: {phase} after {from:?} at line {}", line_number + 1)
            }
        };
    }
    Ok(counts)
}

pub(crate) fn check_capture(directory: &Path) -> Result<BTreeMap<String, usize>> {
    let mut counts = BTreeMap::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .ends_with(b".barriers.tsv")
        {
            continue;
        }
        for (site, count) in check_platform(
            &fs::read_to_string(entry.path())?,
            cfg!(target_os = "macos"),
        )
        .with_context(|| format!("checking {}", entry.path().display()))?
        {
            *counts.entry(site.to_owned()).or_insert(0) += count;
        }
    }
    Ok(counts)
}

#[test]
fn refuses_early_acknowledgement_wrong_volume_and_out_of_order_sync() {
    fn check(trace: &str) -> Result<BTreeMap<&str, usize>> {
        check_platform(trace, false)
    }
    let open = "0\tstore.meta\topen\t3\t9\t0\t0\n";
    let mutation = "0\tstore.meta\tmutation\t3\t9\t0\t0\n";
    let dir = "0\tstore.meta\tdirectory-synced\t3\t9\t3\t11\n";
    let start = "0\tstore.meta\tdevice-barrier-start\t3\t9\t0\t0\n";
    let finish = "0\tstore.meta\tfinished\t3\t9\t0\t0\n";
    let ack = "0\tstore.meta\tacknowledgement\t3\t9\t0\t0\n";
    let native = "0\tstore.meta\tF_FULLFSYNC\t3\t9\t0\t0\n";
    assert!(check_platform(&[open, mutation, dir, start, finish, ack].concat(), true).is_err());
    assert_eq!(
        check_platform(
            &[open, mutation, dir, start, native, finish, ack].concat(),
            true
        )
        .unwrap(),
        BTreeMap::from([("store.meta", 1)])
    );
    let other_volume = dir.replace("\t3\t11", "\t4\t11");
    assert!(check(&[open, mutation, &other_volume].concat()).is_err());
    assert!(check(&[open, mutation, ack].concat()).is_err());
    assert!(check(&[open, mutation, start].concat()).is_err());
    assert!(check(&[open, mutation, dir, start, ack].concat()).is_err());
    assert!(
        check(&[open, mutation, dir, start].concat())
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        check(&[open, mutation, dir, start, finish, ack].concat()).unwrap(),
        BTreeMap::from([("store.meta", 1)])
    );
    assert_eq!(
        check(&[open, dir, start, finish, ack].concat()).unwrap(),
        BTreeMap::from([("store.meta", 1)])
    );
}

#[test]
fn held_publication_barrier_produces_native_ordering_evidence() {
    const CHILD_ENV: &str = "WHEAT_PUBLICATION_ORDER_TEST_CHILD";
    if let Some(root) = std::env::var_os(CHILD_ENV) {
        let root = Path::new(&root);
        fs::write(root.join("prepared"), b"prepared value").unwrap();
        let file = fs::OpenOptions::new()
            .write(true)
            .open(root.join("prepared"))
            .unwrap();
        file.sync_all().unwrap();
        let parent = fs::File::open(root).unwrap();
        let barrier = wheat_store::PublicationBarrier::new("test.native-metadata", &file).unwrap();
        barrier.check_directory(&parent).unwrap();
        fs::rename(root.join("prepared"), root.join("published")).unwrap();
        barrier.mutated();
        barrier.sync_directory(&parent).unwrap();
        barrier.finish().unwrap().acknowledge();
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let evidence = root.join("evidence");
    fs::create_dir(&evidence).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "publication_order::held_publication_barrier_produces_native_ordering_evidence",
        ])
        .env(CHILD_ENV, &root)
        .env("WHEAT_PUBLICATION_TEST_TRACE_DIR", &evidence)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(fs::read(root.join("published")).unwrap(), b"prepared value");
    assert_eq!(
        check_capture(&evidence).unwrap(),
        BTreeMap::from([("test.native-metadata".into(), 1)])
    );
}

#[test]
fn separate_mount_rename_refuses_without_copying() {
    use std::os::unix::fs::MetadataExt;

    let other = std::env::var_os("WHEAT_TEST_OTHER_VOLUME");
    #[cfg(target_os = "linux")]
    let other = other.or_else(|| Some("/dev/shm".into()));
    let Some(other) = other else { return };
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir_in(other).unwrap();
    assert_ne!(
        source.path().metadata().unwrap().dev(),
        destination.path().metadata().unwrap().dev()
    );
    let prepared = source.path().join("staged");
    let live = destination.path().join("live");
    fs::write(&prepared, b"prepared").unwrap();
    fs::write(&live, b"previous").unwrap();
    let error = fs::rename(&prepared, &live).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::CrossesDevices);
    assert_eq!(fs::read(prepared).unwrap(), b"prepared");
    assert_eq!(fs::read(live).unwrap(), b"previous");
}
