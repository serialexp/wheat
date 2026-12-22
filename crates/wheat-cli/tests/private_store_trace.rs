//! Opt-in Linux syscall audit of private-store and workspace-control writes.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use wheat_server::server::ServerConfig;
use wheat_store::RepositoriesDirectory;

use crate::remote_support::{git, serve_repos_dir_configured, workspace_store, write_config};

#[path = "private_store_trace/checker.rs"]
mod checker;

const WHEAT: &str = env!("CARGO_BIN_EXE_wheat");
const CHILD: &str = "private_store_trace::traced_repository_operation";
const DISPATCH: &str = "WHEAT_PRIVATE_STORE_TRACE_CHILD";
const TRACE_SYSCALLS: &str =
    "trace=%file,clone,clone3,fork,vfork,fchdir,execve,execveat,ftruncate,fallocate";
const LARGE: usize = 192 * 1024;

#[test]
#[ignore = "requires Linux strace; run with just private-store-trace"]
fn audits_private_store_cli_paths() {
    let mut traces = tempfile::Builder::new();
    traces.prefix("wheat-private-store-trace-");
    let (directory, _temporary) =
        if let Some(parent) = std::env::var_os("WHEAT_PRIVATE_STORE_TRACE_DIR") {
            let directory = traces.tempdir_in(parent).unwrap().keep();
            eprintln!("Private-store traces: {}", directory.display());
            (directory, None)
        } else {
            let temporary = traces.tempdir().unwrap();
            (temporary.path().to_owned(), Some(temporary))
        };
    let mut audit = Audit {
        directory: directory.canonicalize().unwrap(),
        findings: Vec::new(),
    };
    for (name, fixture) in [
        ("status", status as Fixture),
        ("add", add),
        ("commit", commit),
        ("repack", repack),
        ("local-config-set", local_config_set),
        ("fork", fork),
        ("bundle-export", bundle_export),
        ("bundle-import", bundle_import),
        ("submodule-checkout", submodule_checkout),
        ("projection", projection),
        ("restore", restore),
    ] {
        // Helpers shared with other integration tests panic on setup failure. A broken
        // fixture must be reported, but must not hide problems in the rest of the matrix.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fixture(&mut audit))) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => audit.findings.push(format!("{name}: {error:#}")),
            Err(payload) => {
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                audit
                    .findings
                    .push(format!("{name}: fixture panicked: {message}"));
            }
        }
    }
    assert!(
        audit.findings.is_empty(),
        "private-store trace audit reported {} finding(s):\n{}",
        audit.findings.len(),
        audit.findings.join("\n"),
    );
}

type Fixture = fn(&mut Audit) -> Result<()>;

struct Audit {
    directory: PathBuf,
    findings: Vec<String>,
}

impl Audit {
    fn run(
        &mut self,
        operation: &str,
        cwd: &Path,
        roots: &[&Path],
        command: &Command,
    ) -> Result<Output> {
        self.run_with_checkout(operation, cwd, roots, command, None)
    }

    fn run_with_checkout(
        &mut self,
        operation: &str,
        cwd: &Path,
        roots: &[&Path],
        command: &Command,
        checkout: Option<(&Path, &Path, &checker::GitTools)>,
    ) -> Result<Output> {
        let cwd = cwd
            .canonicalize()
            .context("canonicalizing trace initial cwd")?;
        let trace_path = self.directory.join(format!("{operation}.strace"));
        let mut tracer = Command::new("strace");
        tracer
            .current_dir(&cwd)
            .args(["-f", "-yy", "-q", "-s", "4096", "-e", TRACE_SYSCALLS, "-o"])
            .arg(&trace_path)
            .args(["-k", "--stack-trace-frame-limit=10"])
            .arg("--")
            .arg(command.get_program())
            .args(command.get_args());
        for (key, value) in command.get_envs() {
            match value {
                Some(value) => {
                    tracer.env(key, value);
                }
                None => {
                    tracer.env_remove(key);
                }
            }
        }
        // Set a reproducible, non-private umask in the child only. Do not let the
        // audit silently depend on the developer's shell umask.
        // SAFETY: umask is async-signal-safe and the closure neither allocates nor locks.
        unsafe {
            tracer.pre_exec(|| {
                libc::umask(0o022);
                Ok(())
            });
        }
        let output = tracer
            .output()
            .context("running strace (is it installed and is ptrace allowed?)")?;
        let report = (|| -> Result<checker::Report> {
            let trace = fs::read_to_string(&trace_path).context("reading strace output")?;
            ensure!(!trace.trim().is_empty(), "strace produced an empty trace");
            checker::audit_with_checkout(&trace, roots, operation, &cwd, checkout)
                .map_err(anyhow::Error::msg)
        })();
        let findings = match report {
            Ok(report) => {
                if checkout.is_some() {
                    eprintln!(
                        "{operation}: {} operands attributed to Git in its held checkout",
                        report.checkout_handoffs.len()
                    );
                }
                eprintln!(
                    "{operation}: {} SQLite VFS operands, {} unclassified operands",
                    report.sqlite_handoffs.len(),
                    report.findings.len()
                );
                // Keep reviewed operands in the report, but fail the gate only
                // on unexpected operands or fixture errors.
                for operand in report
                    .checkout_handoffs
                    .iter()
                    .chain(&report.sqlite_handoffs)
                {
                    eprintln!("reviewed {operand}");
                }
                report.findings
            }
            Err(error) => vec![format!("{operation}: could not audit trace: {error:#}")],
        };
        if !findings.is_empty()
            || !output.status.success()
            || std::env::var_os("WHEAT_PRIVATE_STORE_TRACE_DIR").is_some()
        {
            eprintln!("{operation}: trace {}", trace_path.display());
        }
        self.findings.extend(findings);
        successful(command, output)
    }
}

struct Sandbox {
    _directory: tempfile::TempDir,
    root: PathBuf,
    stores: PathBuf,
    config: PathBuf,
}

impl Sandbox {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let stores = root.join("stores");
        let config = root.join("config");
        write_config(&config);
        Ok(Self {
            _directory: directory,
            root,
            stores,
            config,
        })
    }

    fn command(&self, args: &[&str]) -> Command {
        wheat(&self.stores, &self.config, args)
    }

    fn run(&self, args: &[&str]) -> Result<Output> {
        let mut command = self.command(args);
        let output = command.current_dir(&self.root).output()?;
        successful(&command, output)
    }

    fn workspace(&self) -> Result<PathBuf> {
        let workspace = self.root.join("workspace");
        self.run(&["init", utf8(&workspace)])?;
        Ok(workspace)
    }

    fn workspace_trace(
        &self,
        audit: &mut Audit,
        name: &str,
        workspace: &Path,
        args: &[&str],
    ) -> Result<Output> {
        let store = workspace_store(workspace).canonicalize()?;
        let mut command = self.command(&["--workspace", utf8(workspace)]);
        command.args(args);
        audit.run(name, &self.root, &[&self.stores, &store], &command)
    }

    fn populated_workspace(&self) -> Result<PathBuf> {
        let workspace = self.workspace()?;
        self.run(&[
            "--workspace",
            utf8(&workspace),
            "change",
            "new",
            "-m",
            "seed",
            "--path",
            "tracked.txt",
            "--value",
            "tracked bytes",
        ])?;
        self.run(&["--workspace", utf8(&workspace), "materialize"])?;
        Ok(workspace)
    }
}

fn wheat(stores: &Path, config: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(WHEAT);
    command
        .args(args)
        .env("WHEAT_STORE_HOME", stores)
        .env("XDG_CONFIG_HOME", config)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("no_proxy", "127.0.0.1,localhost")
        .env("NO_PROXY", "127.0.0.1,localhost");
    command
}

fn successful(command: &Command, output: Output) -> Result<Output> {
    ensure!(
        output.status.success(),
        "{command:?} exited {}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("fixture paths must be UTF-8")
}

fn result(output: &Output) -> Result<Value> {
    let mut document: Value = serde_json::from_slice(&output.stdout)?;
    Ok(document["result"].take())
}

fn stale_packed_temporary(workspace: &Path) -> Result<PathBuf> {
    // The packed catalog recognizes `.tmp` plus six alphanumeric bytes as debris
    // from an interrupted write. Prove that each fixture reaches that cleanup.
    let path = workspace_store(workspace).join("storage/packed/.tmpDead01");
    fs::write(&path, b"interrupted packed write")?;
    Ok(path)
}

fn status(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let workspace = fixture.populated_workspace()?;
    fs::write(workspace.join("tracked.txt"), "dirty")?;
    let stale = stale_packed_temporary(&workspace)?;
    let output =
        fixture.workspace_trace(audit, "status", &workspace, &["--format=json", "status"])?;
    ensure!(
        result(&output)?["changes"][0]["path"] == "tracked.txt",
        "status missed tracked edit"
    );
    ensure!(
        !stale.try_exists()?,
        "status did not clean packed temporary"
    );
    Ok(())
}

fn add(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let workspace = fixture.populated_workspace()?;
    fs::write(workspace.join("large.bin"), vec![0xa5; LARGE])?;
    let output = fixture.workspace_trace(
        audit,
        "add",
        &workspace,
        &[
            "--format=json",
            "add",
            "large.bin",
            "-m",
            "large streamed file",
        ],
    )?;
    let added = result(&output)?;
    ensure!(
        added["paths"] == 1 && added["revision"].is_string(),
        "large file was not added: {added}"
    );
    Ok(())
}

fn commit(audit: &mut Audit) -> Result<()> {
    // Wheat commits initial content as a revision via `change new`; there is no
    // literal `wheat commit` command.
    let fixture = Sandbox::new()?;
    let workspace = fixture.workspace()?;
    let output = fixture.workspace_trace(
        audit,
        "commit",
        &workspace,
        &[
            "--format=json",
            "change",
            "new",
            "-m",
            "initial revision",
            "--path",
            "committed",
            "--value",
            "one",
        ],
    )?;
    ensure!(
        result(&output)?["revision"].is_string(),
        "no revision committed"
    );
    Ok(())
}

fn repack(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let workspace = fixture.populated_workspace()?;
    let stale = stale_packed_temporary(&workspace)?;
    let output = fixture.workspace_trace(
        audit,
        "repack",
        &workspace,
        &["--format=json", "repack", "--force"],
    )?;
    let result = result(&output)?;
    ensure!(
        result["validated"] == true && result["no_op"] == false,
        "fixture did not repack: {result}"
    );
    ensure!(
        !stale.try_exists()?,
        "repack did not clean packed temporary"
    );
    Ok(())
}

fn local_config_set(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let workspace = fixture.workspace()?;
    fixture.workspace_trace(
        audit,
        "local-config-set",
        &workspace,
        &["config", "set", "actor.name", "Local Test Actor"],
    )?;
    let config = fs::read_to_string(workspace_store(&workspace).join("config.json"))?;
    ensure!(
        config.contains("Local Test Actor"),
        "local store config was not updated"
    );
    Ok(())
}

fn projection(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let workspace = fixture.populated_workspace()?;
    let store = workspace_store(&workspace);
    let remote = fixture.root.join("remote.git");
    // A disposable local receiver; nothing leaves the fixture directory.
    git(&fixture.root, &["init", "--bare", utf8(&remote)]);
    fixture.workspace_trace(
        audit,
        "projection",
        &workspace,
        &["push", utf8(&remote), "--to", "refs/heads/main"],
    )?;
    ensure!(
        store.join("projections/git.git").is_dir(),
        "no Git projection created"
    );
    Ok(())
}

fn restore(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let workspace = fixture.populated_workspace()?;
    let file = workspace.join("tracked.txt");
    let original = fs::read(&file)?;
    fs::write(&file, "dirty")?;
    fixture.workspace_trace(audit, "restore", &workspace, &["restore", "tracked.txt"])?;
    ensure!(
        fs::read(file)? == original,
        "restore did not replace the tracked file"
    );
    Ok(())
}

fn submodule_checkout(audit: &mut Audit) -> Result<()> {
    let (root, workspace, base) = crate::submodules::private_store_trace_fixture();
    let root = root.path().canonicalize()?;
    let workspace = workspace.canonicalize()?;
    let stores = root.join("stores");
    let store = workspace_store(&workspace).canonicalize()?;
    let command = wheat(
        &stores,
        &root.join("config"),
        &[
            "--workspace",
            utf8(&workspace),
            "submodule",
            "update",
            "--base-url",
            &base,
        ],
    );
    let tools = submodule_git_tools()?;
    audit.run_with_checkout(
        "submodule-checkout",
        &root,
        &[&stores, &store],
        &command,
        Some((Path::new(WHEAT), &workspace.join(".wheat"), &tools)),
    )?;
    ensure!(
        fs::read(workspace.join("vendor/lib/lib.txt"))? == b"one\n",
        "submodule checkout did not reach the pinned commit"
    );
    Ok(())
}

fn submodule_git_tools() -> Result<checker::GitTools> {
    use std::os::unix::fs::PermissionsExt as _;

    let launcher = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("git"))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .context("locating the fixture Git executable")?
        .canonicalize()?;
    let output = successful(
        &Command::new(&launcher),
        Command::new(&launcher).arg("--exec-path").output()?,
    )?;
    let exec_path = Path::new(std::str::from_utf8(&output.stdout)?.trim()).canonicalize()?;
    Ok(checker::GitTools {
        launcher,
        installed: exec_path
            .parent()
            .and_then(Path::parent)
            .and_then(|prefix| prefix.join("bin/git").canonicalize().ok()),
        dispatcher: exec_path.join("git").canonicalize().ok(),
        http: exec_path.join("git-remote-http").canonicalize().ok(),
    })
}

const PARENT: &str = "team/repo";
const FORK: &str = "fork/repo";

fn create_repository(path: &Path) -> Result<()> {
    tokio::runtime::Runtime::new()?
        .block_on(RepositoriesDirectory::new(path).create_empty(PARENT, "main"))?;
    Ok(())
}

fn child_command(operation: &str) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--ignored", "--exact", CHILD, "--nocapture"])
        .env(DISPATCH, operation);
    Ok(command)
}

fn fork(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let repos = fixture.root.join("source");
    create_repository(&repos)?;
    audit.run("fork", &fixture.root, &[&repos], &child_command("fork")?)?;
    ensure!(
        RepositoriesDirectory::new(&repos).locate(FORK)?.is_some(),
        "fork was not created"
    );
    Ok(())
}

fn setup_bundle(fixture: &Sandbox) -> Result<()> {
    let source = fixture.root.join("source");
    fs::create_dir(fixture.root.join("exchange"))?;
    create_repository(&source)?;
    RepositoriesDirectory::new(&source).fork(PARENT, FORK)?;
    let server = serve_repos_dir_configured(&source, ServerConfig::new());
    let workspace = fixture.root.join("publisher");
    fixture.run(&["clone", &server.url, utf8(&workspace)])?;
    fixture.run(&[
        "--workspace",
        utf8(&workspace),
        "change",
        "new",
        "-m",
        "bundle content",
        "--path",
        "bundle.txt",
        "--value",
        "bundle content",
    ])?;
    fixture.run(&["--workspace", utf8(&workspace), "publish"])?;
    Ok(())
}

fn bundle_export(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    setup_bundle(&fixture)?;
    audit.run(
        "bundle-export",
        &fixture.root,
        &[
            &fixture.root.join("source"),
            &fixture.root.join("exchange"),
            &fixture.stores,
        ],
        &child_command("bundle-export")?,
    )?;
    ensure!(
        fixture
            .root
            .join("exchange/bundle/bundle.manifest")
            .is_file(),
        "no bundle written"
    );
    Ok(())
}

fn bundle_import(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    setup_bundle(&fixture)?;
    bundle_child(&fixture.root, "bundle-export")?;
    let target = fixture.root.join("target");
    fs::create_dir(&target)?;
    audit.run(
        "bundle-import",
        &fixture.root,
        &[&target, &fixture.root.join("exchange"), &fixture.stores],
        &child_command("bundle-import")?,
    )?;
    let repositories = RepositoriesDirectory::new(&target);
    ensure!(
        repositories.locate(PARENT)?.is_some() && repositories.locate(FORK)?.is_some(),
        "network was not imported"
    );
    Ok(())
}

#[test]
#[ignore = "private-store trace subprocess; launched by audits_private_store_cli_paths"]
fn traced_repository_operation() -> Result<()> {
    let Ok(operation) = std::env::var(DISPATCH) else {
        return Ok(());
    };
    let root = std::env::current_dir()?;
    match operation.as_str() {
        // The store API is the shipped surface for forking; there is no CLI entry.
        "fork" => {
            RepositoriesDirectory::new(root.join("source")).fork(PARENT, FORK)?;
            Ok(())
        }
        // Trace server threads as well as the real client command: the private
        // bundle and storage I/O runs on the server, not in `wheat admin`.
        "bundle-export" | "bundle-import" => bundle_child(&root, &operation),
        _ => anyhow::bail!("unknown private-store trace fixture: {operation}"),
    }
}

fn bundle_child(root: &Path, operation: &str) -> Result<()> {
    let importing = operation == "bundle-import";
    let repos = root.join(if importing { "target" } else { "source" });
    let mut config = ServerConfig::new();
    config.exchange_dir = Some(root.join("exchange"));
    let server = serve_repos_dir_configured(&repos, config);
    let endpoint = format!("wheat://{}", server.addr);
    let mut command = wheat(
        &root.join("stores"),
        &root.join("config"),
        &["--format=json", "admin", "--server", &endpoint],
    );
    command.current_dir(root);
    let names_path = root.join("bundle-names.txt");
    if importing {
        let names = fs::read_to_string(names_path)?;
        command.args(["import", "bundle"]);
        for name in names.lines() {
            command.args(["--name", name]);
        }
        let output = command.output()?;
        successful(&command, output)?;
    } else {
        command.args(["export", PARENT, "bundle"]);
        let output = command.output()?;
        let result = result(&successful(&command, output)?)?;
        let message = result["message"]
            .as_str()
            .context("export omitted its message")?;
        let names: Vec<_> = message
            .lines()
            .filter_map(|line| line.strip_prefix("repository "))
            .map(|name| name.replacen(' ', "=", 1))
            .collect();
        ensure!(
            names.len() == 2,
            "expected parent and fork in the bundle: {message}"
        );
        fs::write(names_path, names.join("\n"))?;
    }
    Ok(())
}
