//! Optimized native APFS comparison for the Linux-only benchmark suite's
//! staging case. `TMPDIR` chooses the volume; `--smoke` runs 16, not 4096, leaves.

#[cfg(target_os = "macos")]
#[path = "../src/submodule_stage_fixture.rs"]
mod fixture;

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    let files = if std::env::args().any(|arg| arg == "--smoke") {
        16
    } else {
        4096
    };
    let batched = tempfile::tempdir()?;
    let individual = tempfile::tempdir()?;
    let batched = fixture::measure(batched.path(), files, false)?;
    let individual = fixture::measure(individual.path(), files, true)?;
    println!("files\tfile_bytes\tbatched_write_and_sync_seconds\tper_file_write_and_flush_seconds");
    println!(
        "{files}\t{}\t{batched:.6}\t{individual:.6}",
        fixture::BYTES_PER_FILE
    );
    let cycles = if files == 16 { 16 } else { 1000 };
    let calibration = tempfile::tempdir()?;
    for full in [false, true] {
        println!(
            "calibration\t{}\t{cycles}\t{:.6}",
            if full { "F_FULLFSYNC" } else { "fsync" },
            calibrate(calibration.path(), cycles, full)?
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn calibrate(root: &std::path::Path, cycles: usize, full: bool) -> anyhow::Result<f64> {
    use std::{
        fs::File,
        io::{Seek, Write},
        os::fd::AsRawFd as _,
        time::Instant,
    };
    let mut file = File::create_new(root.join(if full { "full" } else { "plain" }))?;
    let mut block = [0u8; fixture::BYTES_PER_FILE];
    let started = Instant::now();
    for i in 0..cycles {
        block[..8].copy_from_slice(&(i as u64).to_le_bytes());
        file.rewind()?;
        file.write_all(&block)?;
        loop {
            // SAFETY: `file` is held open and neither call accesses raw pointers.
            let status = unsafe {
                if full {
                    libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC)
                } else {
                    libc::fsync(file.as_raw_fd())
                }
            };
            if status == 0 {
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }
    Ok(started.elapsed().as_secs_f64() * 1_000_000.0 / cycles as f64)
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("this comparison is specific to the Darwin device barrier");
    std::process::exit(2);
}
