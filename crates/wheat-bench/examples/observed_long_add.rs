//! Native release probe for adopting an already stored long blob on a new path.
//! Pass an absolute path to the prebuilt release `wheat` and an explicit scratch
//! parent on the volume under test. `--smoke` still crosses the chunking threshold.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {
    eprintln!("observed_long_add requires Linux or macOS wait4 accounting");
    std::process::exit(2);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> anyhow::Result<()> {
    native::run()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native {
    use std::{
        fs::{self, File},
        io::{self, Read, Seek, Write},
        os::unix::process::ExitStatusExt as _,
        path::{Path, PathBuf},
        process::{Child, Command, ExitStatus, Stdio},
        time::Instant,
    };

    use anyhow::{Context as _, Result, ensure};
    use clap::Parser;
    use serde_json::Value;
    use wheat_core::{ContentId, RevisionId};

    const MIB: usize = 1024 * 1024;
    const BLOCK: usize = 64 * 1024;
    const PREFIX: usize = 2 * 1024;
    const LARGE_BYTES: usize = 1024 * MIB;
    const SMOKE_BYTES: usize = 24 * MIB;
    // Same count contracts as the Linux large_file case; wall time is evidence only.
    const RSS_BUDGET: u64 = 192 * MIB as u64;
    const OBSERVED_GROWTH_BUDGET: i128 = MIB as i128;
    const MAX_COMMAND_OUTPUT: u64 = 64 * 1024;

    #[derive(Parser)]
    struct Args {
        /// Absolute path to the prebuilt release wheat executable.
        #[arg(long)]
        wheat: PathBuf,
        /// Absolute path to an existing directory on the volume being tested.
        #[arg(long)]
        scratch_parent: PathBuf,
        /// Run the same assertions with a 24 MiB chunked file.
        #[arg(long)]
        smoke: bool,
    }

    pub(super) fn run() -> Result<()> {
        let args = Args::parse();
        ensure!(
            args.wheat.is_absolute() && args.scratch_parent.is_absolute(),
            "wheat and scratch parent must be absolute paths"
        );
        let wheat = args.wheat.canonicalize().context("locate prebuilt wheat")?;
        let parent = args
            .scratch_parent
            .canonicalize()
            .context("locate scratch parent")?;
        let scratch = tempfile::Builder::new()
            .prefix("observed-long-add-")
            .tempdir_in(&parent)?;
        let fixture = Fixture::new(&wheat, scratch.path())?;
        let length = if args.smoke { SMOKE_BYTES } else { LARGE_BYTES };

        let (version, _) = fixture.capture(&["--version"])?;
        fixture.capture(&["init"])?;
        fs::write(
            fixture.workspace.join(".wheat.json"),
            format!(r#"{{"format":"wheat-repository","version":1,"max_file_bytes":{length}}}"#),
        )?;

        let id = write_source(&fixture.workspace.join("first.bin"), length)?;
        let first = fixture.add("first.bin", "initial long file", id)?;
        ensure!(first.growth > 0, "first add did not grow the fresh store");
        // At scale, a second whole copy with the same compression as the first
        // must be large enough to fail the observed-growth contract.
        ensure!(
            args.smoke || first.growth >= 8 * OBSERVED_GROWTH_BUDGET,
            "first add grew the fresh store by only {} bytes; fixture compresses too well to detect a duplicate",
            first.growth
        );
        // Write a distinct regular file, not an alias of the first inode. Both adds
        // take a source of identical bytes through the real workspace capture path.
        let second_id = write_source(&fixture.workspace.join("observed.bin"), length)?;
        ensure!(second_id == id, "fixture paths have different content IDs");
        let observed = fixture.add("observed.bin", "observed long file", id)?;
        ensure!(
            first.revision != observed.revision,
            "observed add did not install a new revision"
        );
        ensure!(
            observed.growth <= OBSERVED_GROWTH_BUDGET,
            "observed add grew the store by {} bytes (budget {OBSERVED_GROWTH_BUDGET})",
            observed.growth
        );
        let read = fixture.read_back(id, length)?;

        println!("# cli: {} ({})", wheat.display(), version.trim());
        println!(
            "# platform: {} {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        println!("# scratch_parent: {}", parent.display());
        println!("# rss_budget_bytes: {RSS_BUDGET}");
        println!("# observed_store_growth_budget_bytes: {OBSERVED_GROWTH_BUDGET}");
        println!(
            "phase\tfile_bytes\twall_seconds\tpeak_rss_bytes\tlogical_store_growth_bytes\trevision\tcontent"
        );
        for (phase, add) in [("first_add", first), ("observed_add", observed)] {
            println!(
                "{phase}\t{length}\t{:.6}\t{}\t{}\t{}\t{id}",
                add.timing.seconds, add.timing.rss, add.growth, add.revision
            );
        }
        println!(
            "read_back\t{length}\t{:.6}\t{}\t-\t-\t{id}",
            read.seconds, read.rss
        );
        Ok(())
    }

    struct Fixture<'a> {
        wheat: &'a Path,
        scratch: &'a Path,
        workspace: PathBuf,
        stores: PathBuf,
    }

    impl<'a> Fixture<'a> {
        fn new(wheat: &'a Path, scratch: &'a Path) -> Result<Self> {
            let config = scratch.join("config/wheat");
            fs::create_dir_all(&config)?;
            fs::write(
                config.join("config.json"),
                r#"{"format":"wheat-config","version":1,"actor":{"name":"Wheat Bench","email":"wheat-bench@example.invalid"}}"#,
            )?;
            fs::create_dir(scratch.join("home"))?;
            fs::create_dir(scratch.join("tmp"))?;
            let workspace = scratch.join("workspace");
            fs::create_dir(&workspace)?;
            Ok(Self {
                wheat,
                scratch,
                workspace,
                stores: scratch.join("stores"),
            })
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut command = Command::new(self.wheat);
            command
                .env_clear()
                .env("HOME", self.scratch.join("home"))
                .env("TMPDIR", self.scratch.join("tmp"))
                .env("XDG_CONFIG_HOME", self.scratch.join("config"))
                .env("WHEAT_STORE_HOME", &self.stores)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .current_dir(&self.workspace)
                .stdin(Stdio::null())
                .args(args);
            command
        }

        fn capture(&self, args: &[&str]) -> Result<(String, Timing)> {
            let stdout = tempfile::tempfile_in(self.scratch)?;
            let stderr = tempfile::tempfile_in(self.scratch)?;
            let started = Instant::now();
            let child = self
                .command(args)
                .stdout(stdout.try_clone()?)
                .stderr(stderr.try_clone()?)
                .spawn()
                .with_context(|| format!("start wheat {args:?}"))?;
            let (status, timing) = measure(child, started)?;
            let stdout = read_small(stdout)?;
            ensure!(
                status.success(),
                "wheat {args:?} exited with {status}\nstdout: {stdout}\nstderr: {}",
                read_small(stderr)?
            );
            Ok((stdout, timing))
        }

        fn json(&self, args: &[&str]) -> Result<(Value, Timing)> {
            let (stdout, timing) = self.capture(args)?;
            ensure!(
                !stdout.trim().is_empty(),
                "wheat {args:?} produced no stdout"
            );
            let envelope: Value = serde_json::from_str(&stdout)
                .with_context(|| format!("decode wheat {args:?} output"))?;
            let result = envelope
                .get("result")
                .context("missing CLI result")?
                .clone();
            Ok((result, timing))
        }

        fn add(&self, path: &str, title: &str, id: ContentId) -> Result<Added> {
            let (created, _) =
                self.json(&["--format=json", "change", "new", "--message", title])?;
            let predecessor: RevisionId = revision(&created)?;
            let before = directory_bytes(&self.stores)?;
            let (result, timing) = self.json(&["--format=json", "add", path])?;
            let after = directory_bytes(&self.stores)?;
            ensure!(
                result["paths"] == 1 && result["change"] == created["change"],
                "add did not capture exactly one path to the new change: {result}"
            );
            let revision = revision(&result)?;
            ensure!(
                revision != predecessor,
                "add did not create a new revision for {path}"
            );
            timing.require_bounded(path)?;

            // Resolve the *retained revision*, not the live workspace file. This
            // proves that the positive add published the new path and correct ID.
            let (diff, _) = self.json(&[
                "--format=json",
                "diff",
                "--revision",
                &revision.to_string(),
                path,
            ])?;
            let files = diff["files"]
                .as_array()
                .context("missing immutable diff files")?;
            ensure!(
                files.len() == 1
                    && files[0]["path"] == path
                    && files[0]["change"] == "added"
                    && files[0]["new"]["content"] == id.to_string(),
                "revision {revision} does not add {path} as {id}: {diff}"
            );
            Ok(Added {
                revision,
                timing,
                growth: i128::from(after) - i128::from(before),
            })
        }

        fn read_back(&self, id: ContentId, length: usize) -> Result<Timing> {
            let stderr = tempfile::tempfile_in(self.scratch)?;
            let started = Instant::now();
            let mut child = self
                .command(&["cat", "--no-limit", &id.to_string()])
                .stdout(Stdio::piped())
                .stderr(stderr.try_clone()?)
                .spawn()
                .context("start wheat cat --no-limit")?;
            let mut stdout = child.stdout.take().expect("stdout was piped");
            let verified = verify_stream(&mut stdout, length);
            // If verification stops before EOF, closing the pipe lets the child
            // terminate instead of blocking forever on an unread full pipe.
            drop(stdout);
            let (status, timing) = measure(child, started)?;
            if !status.success() || verified.is_err() {
                let stderr = read_small(stderr)?;
                verified
                    .with_context(|| format!("read-back of {id} failed ({status}): {stderr}"))?;
                anyhow::bail!("wheat cat exited with {status}: {stderr}");
            }
            timing.require_bounded("read_back")?;
            Ok(timing)
        }
    }

    struct Added {
        revision: RevisionId,
        timing: Timing,
        growth: i128,
    }

    fn revision(result: &Value) -> Result<RevisionId> {
        Ok(result["revision"]
            .as_str()
            .context("missing revision ID")?
            .parse()?)
    }

    fn directory_bytes(path: &Path) -> io::Result<u64> {
        let mut bytes = 0;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                bytes += directory_bytes(&entry.path())?;
            } else if metadata.is_file() {
                bytes += metadata.len();
            }
        }
        Ok(bytes)
    }

    fn fill_block(block: &mut [u8], index: usize) {
        // The ordinal makes the blocks (and aligned chunks) distinct. Vary 2 KiB
        // per block so a compressed duplicate would still exceed the store-growth
        // budget at 1 GiB. The rest of the reusable buffer stays zero.
        let mut state = index as u64 + 1;
        block[..8].copy_from_slice(&state.to_le_bytes());
        for word in block[8..PREFIX].chunks_exact_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            word.copy_from_slice(&state.to_le_bytes());
        }
    }

    fn write_source(path: &Path, length: usize) -> Result<ContentId> {
        let mut file = File::create_new(path)?;
        let mut hasher = ContentId::hasher();
        let mut block = vec![0u8; BLOCK];
        for (index, offset) in (0..length).step_by(BLOCK).enumerate() {
            fill_block(&mut block, index);
            let bytes = &block[..(length - offset).min(BLOCK)];
            file.write_all(bytes)?;
            hasher.update(bytes);
        }
        Ok(ContentId::from_digest(*hasher.finalize().as_bytes()))
    }

    fn verify_stream(mut input: impl Read, length: usize) -> Result<()> {
        let mut expected = vec![0u8; BLOCK];
        let mut actual = vec![0u8; BLOCK];
        for (index, offset) in (0..length).step_by(BLOCK).enumerate() {
            fill_block(&mut expected, index);
            let size = (length - offset).min(BLOCK);
            input
                .read_exact(&mut actual[..size])
                .with_context(|| format!("read block at byte {offset}"))?;
            ensure!(
                actual[..size] == expected[..size],
                "wrong contents in read-back block at byte {offset}"
            );
        }
        ensure!(
            input.read(&mut [0])? == 0,
            "read-back exceeded {length} bytes"
        );
        Ok(())
    }

    fn read_small(mut file: File) -> Result<String> {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(MAX_COMMAND_OUTPUT + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_COMMAND_OUTPUT,
            "small CLI command exceeded output limit"
        );
        Ok(String::from_utf8(bytes)?)
    }

    struct Timing {
        seconds: f64,
        rss: u64,
    }

    impl Timing {
        fn require_bounded(&self, phase: &str) -> Result<()> {
            ensure!(
                (1..=RSS_BUDGET).contains(&self.rss),
                "{phase}: peak RSS was {} bytes (budget {RSS_BUDGET})",
                self.rss
            );
            Ok(())
        }
    }

    #[cfg(target_os = "linux")]
    const RSS_UNIT_BYTES: u64 = 1024;
    #[cfg(target_os = "macos")]
    const RSS_UNIT_BYTES: u64 = 1;

    fn measure(child: Child, started: Instant) -> Result<(ExitStatus, Timing)> {
        let pid = libc::pid_t::try_from(child.id()).context("child pid out of range")?;
        let mut status = 0;
        // SAFETY: zero is a valid initial rusage, which wait4 fills on success.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: valid exclusive out pointers; this is the child we spawned.
            if unsafe { libc::wait4(pid, &mut status, 0, &mut usage) } == pid {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error).context("wait4 for wheat");
            }
        }
        drop(child); // wait4 reaped the child; Child has no further wait to do.
        Ok((
            ExitStatus::from_raw(status),
            Timing {
                seconds: started.elapsed().as_secs_f64(),
                rss: u64::try_from(usage.ru_maxrss)? * RSS_UNIT_BYTES,
            },
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn chunked_fixture_roundtrip_rejects_wrong_short_and_overlong_streams() -> Result<()> {
            assert!(SMOKE_BYTES as u64 > wheat_core::CHUNKED_CONTENT_THRESHOLD);
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("fixture");
            let length = BLOCK * 3 + 19;
            let id = write_source(&file, length)?;
            let mut bytes = fs::read(file)?;
            assert_eq!(id, ContentId::of(&bytes));
            assert_ne!(bytes[8..PREFIX], bytes[BLOCK + 8..BLOCK + PREFIX]);
            assert!(bytes[PREFIX..BLOCK].iter().all(|&byte| byte == 0));
            verify_stream(bytes.as_slice(), length)?;
            assert!(verify_stream(&bytes[..length - 1], length).is_err());
            bytes.push(0);
            assert!(verify_stream(bytes.as_slice(), length).is_err());
            bytes.truncate(length);
            bytes[BLOCK] ^= 1;
            assert!(verify_stream(bytes.as_slice(), length).is_err());
            Ok(())
        }

        #[test]
        fn wait4_collects_a_child_exit_and_plausible_native_rss() -> Result<()> {
            let started = Instant::now();
            let child = Command::new("/bin/sh").args(["-c", "exit 7"]).spawn()?;
            let (status, timing) = measure(child, started)?;
            assert_eq!(status.code(), Some(7));
            timing.require_bounded("shell child")?;
            Ok(())
        }
    }
}
