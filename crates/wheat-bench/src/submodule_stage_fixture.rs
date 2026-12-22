//! Shared payload fixture for Linux quick and the narrow native Darwin probe.

use std::{
    fs::{self, File},
    io::Write as _,
    path::Path,
    time::Instant,
};

use anyhow::Result;
use wheat_store::{PublicationBarrier, sync_staged_checkout};

pub(crate) const BYTES_PER_FILE: usize = 4096;
const FILES_PER_DIRECTORY: usize = 64;

pub(crate) fn measure(scratch: &Path, files: usize, per_file: bool) -> Result<f64> {
    let parent = File::open(scratch)?;
    let witness = File::create_new(scratch.join("witness"))?;
    let tree = scratch.join("tree");
    let started = Instant::now();
    // Include the same writes on both sides. Flush a freshly written leaf
    // immediately in the comparator, not a clean vnode read from a prior phase.
    write_fixture(&tree, files, per_file)?;
    let directory = File::open(&tree)?;
    sync_staged_checkout(&directory)?;
    sync_parent(&parent, &witness)?;
    Ok(started.elapsed().as_secs_f64())
}

fn sync_parent(parent: &File, witness: &File) -> Result<()> {
    let barrier = PublicationBarrier::new("bench.submodule-stage", witness)?;
    barrier.sync_directory(parent)?;
    barrier.finish()?.acknowledge();
    Ok(())
}

fn write_fixture(path: &Path, files: usize, per_file: bool) -> Result<()> {
    fs::create_dir(path)?;
    let payload = [0x5a; BYTES_PER_FILE];
    visit_files(
        path,
        files,
        |path| fs::create_dir(path),
        |path| {
            let mut file = File::create_new(path)?;
            file.write_all(&payload)?;
            if per_file {
                wheat_store::Durability::Durable
                    .sync_acknowledged_file("bench.submodule-stage.leaf", &file)?;
            }
            Ok(())
        },
    )
}

fn visit_files(
    path: &Path,
    files: usize,
    mut directory: impl FnMut(&Path) -> std::io::Result<()>,
    mut visit: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<()> {
    use std::fmt::Write as _;
    let mut leaf = path.to_path_buf();
    let mut name = String::with_capacity(16);
    for index in 0..files {
        if index % FILES_PER_DIRECTORY == 0 {
            if index != 0 {
                leaf.pop();
            }
            name.clear();
            write!(name, "d{:04}", index / FILES_PER_DIRECTORY)?;
            leaf.push(&name);
            directory(&leaf)?;
        }
        name.clear();
        write!(name, "f{index:06}")?;
        leaf.push(&name);
        visit(&leaf)?;
        leaf.pop();
    }
    Ok(())
}
