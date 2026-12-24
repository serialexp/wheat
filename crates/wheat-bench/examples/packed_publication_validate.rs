//! Native runner for the Linux quick profile's packed publication case.
//! Set TMPDIR to the target volume for the store and verification scratch.
//! Use --scale large-root for a 256 MiB direct manifest and its catalog hold timings.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {
    eprintln!("packed_publication_validate requires Linux or macOS");
    std::process::exit(2);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../src/packed_publication_fixture.rs"]
mod fixture;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "packed_publication_validate/large_root.rs"]
mod large_root;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> anyhow::Result<()> {
    use anyhow::bail;
    use clap::{Parser, ValueEnum};

    #[derive(Clone, Copy, ValueEnum)]
    enum Scale {
        Full,
        Smoke,
        LargeRoot,
    }

    #[derive(Parser)]
    struct Args {
        #[arg(long, value_enum, default_value_t = Scale::Full)]
        scale: Scale,
    }

    let scale = Args::parse().scale;
    let root = tempfile::tempdir()?;
    let sizes = match scale {
        Scale::Full => fixture::FULL,
        Scale::Smoke => fixture::SMOKE,
        Scale::LargeRoot => return large_root::run(root.path()),
    };
    let samples = fixture::run(root.path(), sizes)?;
    let mut failures = 0;
    println!("records\trecord_bytes\tmeasurement\tvalue\tunit");
    for sample in samples {
        let records = sample.records;
        let bytes = fixture::RECORD_BYTES;
        println!("{records}\t{bytes}\twall\t{:.9}\ts", sample.wall_seconds);
        for metric in sample.metrics {
            println!(
                "{records}\t{bytes}\t{}\t{}\t{}",
                metric.name, metric.value, metric.unit
            );
            if let Some(limit) = metric.at_most
                && metric.value > limit
            {
                failures += 1;
                eprintln!(
                    "n{records}.{}: limit {limit}, got {}",
                    metric.name, metric.value
                );
            }
        }
    }
    if failures > 0 {
        bail!("{failures} packed publication work-count contract violations");
    }
    Ok(())
}
