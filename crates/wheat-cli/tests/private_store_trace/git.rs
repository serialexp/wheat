//! Fixture-only attribution to named Git subprocesses. Not a sandbox for Git
//! configuration, Git helpers, or the process under trace.
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};

use super::{
    descriptor_path,
    descriptors::{Descriptors, number},
    quoted_path, split_args,
};

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Tools {
    // The PATH spelling in execve can be a symlink to a packaging wrapper.
    pub(crate) path_entry: PathBuf,
    pub(crate) launcher: PathBuf,
    pub(crate) installed: Option<PathBuf>,
    pub(crate) dispatcher: Option<PathBuf>,
    pub(crate) http: Option<PathBuf>,
    pub(crate) http_alias: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Handoff {
    pub(crate) wheat: PathBuf,
    pub(crate) tools: Tools,
    pub(crate) target: Target,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum Target {
    Checkout {
        control: PathBuf,
        url: String,
        pin: String,
        may_fetch_pin: bool,
    },
    Projection {
        path: PathBuf,
        source: PathBuf,
        reference: PathBuf,
        oid: String,
        fetch: bool,
    },
}

// Match the exact argv in the fixture, not Git subcommands with arbitrary
// additional options. Use decoded strings so strace's escaping is irrelevant.
fn exact(args: &[&str], expected: &[&OsStr]) -> bool {
    args.len() == expected.len()
        && args.iter().zip(expected).all(|(&arg, expected)| {
            let raw = arg.strip_prefix('"').and_then(|raw| raw.strip_suffix('"'));
            raw.is_some_and(|raw| {
                // Most arguments need no unescaping or allocation.
                if raw.contains('\\') {
                    quoted_path(arg).is_ok_and(|path| path == *expected)
                } else {
                    OsStr::new(raw) == *expected
                }
            })
        })
}

fn strings(args: &[&str], expected: &[&str]) -> bool {
    args.len() == expected.len()
        && args
            .iter()
            .zip(expected)
            .all(|(a, b)| a.strip_prefix('"').and_then(|a| a.strip_suffix('"')) == Some(*b))
}

pub(super) const SUBMODULE_CONFIG: &[&str] = &[
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.https.allow=always",
    "-c",
    "protocol.http.allow=always",
    "-c",
    "protocol.ssh.allow=always",
    "-c",
    "protocol.file.allow=never",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "submodule.recurse=false",
    "-c",
    "core.hooksPath=/dev/null",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Wheat,
    Child,
    Launcher,
    Clone,
    Checkout,
    PinFetch,
    HttpDispatch,
    Http,
    Fetch,
    UpdateRef,
    Unpack,
    Maintenance,
}

#[derive(Clone, Copy)]
struct Task {
    role: Role,
    // Projection is represented by the first stage; checkout stages are added
    // only after the fixture's Wheat process creates them through held dirfds.
    stage: Option<usize>,
    parent: Option<Role>,
    launched: Option<Role>,
}

pub(super) struct Git<'a> {
    fixture: &'a Handoff,
    tasks: HashMap<u32, Task>,
    entered: HashMap<u32, (usize, u32)>,
    parents: HashSet<PathBuf>,
    stages: Vec<PathBuf>,
    live: HashSet<usize>,
    saw_root: bool,
}

impl<'a> Git<'a> {
    pub(super) fn new(fixture: &'a Handoff) -> Self {
        let mut git = Self {
            fixture,
            tasks: HashMap::new(),
            entered: HashMap::new(),
            parents: HashSet::new(),
            stages: Vec::new(),
            live: HashSet::new(),
            saw_root: false,
        };
        if let Target::Projection { path, .. } = &fixture.target {
            git.add_stage(path.clone());
        }
        git
    }

    fn add_stage(&mut self, path: PathBuf) {
        self.live.insert(self.stages.len());
        self.stages.push(path);
    }

    pub(super) fn exit(&mut self, pid: u32) {
        self.tasks.remove(&pid);
        self.entered.remove(&pid);
    }

    pub(super) fn writer(&self, pid: u32, cwd: &Path) -> Option<Writer<'_>> {
        let task = self.tasks.get(&pid)?;
        let index = task.stage?;
        let stage = &self.stages[index];
        if !self.live.contains(&index) || !cwd.starts_with(stage) {
            return None;
        }
        match task.role {
            Role::Clone
            | Role::Checkout
            | Role::PinFetch
            | Role::Http
            | Role::Fetch
            | Role::UpdateRef
            | Role::Unpack
            | Role::Maintenance => Some(Writer {
                stage,
                role: task.role,
                target: &self.fixture.target,
            }),
            _ => None,
        }
    }

    pub(super) fn observe(
        &mut self,
        pid: u32,
        call: &str,
        arguments: &str,
        result: &str,
        descriptors: &Descriptors,
    ) -> Result<(), String> {
        let value = result.split_whitespace().next().unwrap_or_default();
        if value == "-1" {
            return Ok(());
        }
        let task = self.tasks.get(&pid).copied();
        match call {
            "clone" | "clone3" | "fork" | "vfork" => {
                if let (Some(task), Ok(child)) = (task, value.parse::<u32>())
                    && child != 0
                {
                    // Only maintenance's same-image detached worker may write
                    // without exec. Other child tasks must prove their own argv.
                    let inherited =
                        task.role == Role::Maintenance && !arguments.contains("CLONE_THREAD");
                    self.tasks.entry(child).or_insert(Task {
                        role: if inherited {
                            Role::Maintenance
                        } else {
                            Role::Child
                        },
                        stage: if task.role == Role::Wheat {
                            None
                        } else {
                            task.stage
                        },
                        parent: Some(task.role),
                        launched: None,
                    });
                }
            }
            "execve" | "execveat" if value == "0" => {
                self.exec(pid, task, call, arguments, descriptors)?;
                self.entered.remove(&pid);
            }
            "chdir" if value == "0" => {
                self.entered.remove(&pid);
            }
            "fchdir" if value == "0" => {
                self.entered.remove(&pid);
                if !arguments.trim_end().ends_with("(deleted)")
                    && let Some(fd) = number(arguments)
                    && let Some(path) = descriptor_path(arguments)?
                    && let Some(index) = self.live.iter().copied().find(|&i| self.stages[i] == path)
                {
                    // A child can fchdir before strace emits the resumed clone.
                    // It still needs a recognised parent when exec completes.
                    self.entered.insert(pid, (index, fd));
                }
            }
            "mkdirat" if value == "0" && task.is_some_and(|t| t.role == Role::Wheat) => {
                let Target::Checkout { control, .. } = &self.fixture.target else {
                    return Ok(());
                };
                let args = split_args(arguments)?;
                if args[0].starts_with("AT_FDCWD") {
                    return Ok(());
                }
                let Some(parent) = descriptor_path(args[0])? else {
                    return Ok(());
                };
                let leaf = quoted_path(args[1])?;
                if parent == *control && args[2] == "0700" && stage_leaf(leaf.as_os_str()) {
                    self.parents.insert(parent.join(leaf));
                } else if leaf == Path::new("checkout") && self.parents.remove(&parent) {
                    self.add_stage(parent.join(leaf));
                }
            }
            _ => {}
        }
        Ok(())
    }

    // Do this *after* classifying operands but before the next syscall.
    pub(super) fn invalidate(&mut self, path: &Path) {
        self.live.retain(|&i| !self.stages[i].starts_with(path));
        self.parents.remove(path);
    }

    fn exec(
        &mut self,
        pid: u32,
        task: Option<Task>,
        call: &str,
        arguments: &str,
        descriptors: &Descriptors,
    ) -> Result<(), String> {
        self.tasks.remove(&pid);
        let args = split_args(arguments)?;
        let executable = (call == "execve")
            .then(|| quoted_path(args[0]))
            .transpose()?;
        if !self.saw_root {
            self.saw_root = true;
            if executable.as_deref() == Some(&self.fixture.wheat) {
                self.tasks.insert(
                    pid,
                    Task {
                        role: Role::Wheat,
                        stage: None,
                        parent: None,
                        launched: None,
                    },
                );
            }
            return Ok(());
        }
        let (Some(mut task), Some(exe)) = (task, executable) else {
            return Ok(());
        };
        let Some(argv) = args
            .get(1)
            .and_then(|args| args.strip_prefix('[')?.strip_suffix(']'))
        else {
            return Ok(());
        };
        let argv = split_args(argv)?;
        let argv = argv.get(1..).unwrap_or_default();
        let tools = &self.fixture.tools;
        let launcher = exe == tools.path_entry || exe == tools.launcher;
        let installed = tools.installed.as_ref() == Some(&exe);
        let dispatcher = launcher || installed || tools.dispatcher.as_ref() == Some(&exe);
        let mut next = None;
        match task.role {
            Role::Child if task.parent == Some(Role::Wheat) && (launcher || installed) => {
                if let Some(&(stage, fd)) = self.entered.get(&pid)
                    && descriptors.held_directory(pid, fd)
                    && let Some(role) = self.direct_role(argv)
                {
                    task.stage = Some(stage);
                    next = Some(
                        if !installed
                            && tools
                                .installed
                                .as_ref()
                                .is_some_and(|git| *git != tools.launcher)
                        {
                            task.launched = Some(role);
                            Role::Launcher
                        } else {
                            role
                        },
                    );
                }
            }
            Role::Launcher if installed => {
                // No writer credit until a packaging shell wrapper execs Git.
                next = task
                    .launched
                    .filter(|&role| self.direct_role(argv) == Some(role));
            }
            Role::Child if task.stage.is_some() => {
                if dispatcher
                    && task.parent == Some(Role::Fetch)
                    && matches!(argv, [r#""unpack-objects""#, r#""-q""#, header] if pack_header(header))
                {
                    next = Some(Role::Unpack);
                } else if dispatcher
                    && matches!(task.parent, Some(Role::Fetch | Role::PinFetch))
                    && maintenance(argv, task.parent == Some(Role::PinFetch))
                {
                    next = Some(Role::Maintenance);
                } else if let Target::Checkout { url, .. } = &self.fixture.target {
                    if matches!(task.parent, Some(Role::Clone | Role::PinFetch))
                        && dispatcher
                        && strings(argv, &["remote-http", "origin", url])
                    {
                        next = Some(Role::HttpDispatch);
                    } else if matches!(
                        task.parent,
                        Some(Role::Clone | Role::PinFetch | Role::HttpDispatch)
                    ) && (tools.http.as_ref() == Some(&exe) || exe == tools.http_alias)
                        && strings(argv, &["origin", url])
                    {
                        next = Some(Role::Http);
                    }
                }
            }
            _ => {}
        }
        if let Some(role) = next {
            self.tasks.insert(pid, Task { role, ..task });
        }
        Ok(())
    }

    fn direct_role(&self, argv: &[&str]) -> Option<Role> {
        match &self.fixture.target {
            Target::Checkout {
                url,
                pin,
                may_fetch_pin,
                ..
            } => {
                let (config, argv) = argv.split_at_checked(SUBMODULE_CONFIG.len())?;
                if !strings(config, SUBMODULE_CONFIG) {
                    return None;
                }
                if strings(
                    argv,
                    &[
                        "clone",
                        "--quiet",
                        "--no-checkout",
                        "--no-recurse-submodules",
                        "--",
                        url,
                        ".",
                    ],
                ) {
                    Some(Role::Clone)
                } else if strings(argv, &["checkout", "--quiet", "--detach", pin, "--"]) {
                    Some(Role::Checkout)
                } else if *may_fetch_pin
                    && strings(
                        argv,
                        &[
                            "fetch",
                            "--quiet",
                            "--no-recurse-submodules",
                            "--",
                            "origin",
                            pin,
                        ],
                    )
                {
                    Some(Role::PinFetch)
                } else {
                    None
                }
            }
            Target::Projection {
                source,
                reference,
                oid,
                fetch,
                ..
            } => {
                if *fetch {
                    let refspec = format!("+{oid}:{}", reference.display());
                    let args = [
                        "--git-dir=.",
                        "fetch",
                        "--no-tags",
                        "--no-write-fetch-head",
                        "--",
                    ];
                    let (prefix, tail) = argv.split_at_checked(args.len())?;
                    (strings(prefix, &args) && exact(tail, &[source.as_os_str(), refspec.as_ref()]))
                        .then_some(Role::Fetch)
                } else {
                    exact(
                        argv,
                        &[
                            OsStr::new("--git-dir=."),
                            OsStr::new("update-ref"),
                            reference.as_os_str(),
                            OsStr::new(oid),
                        ],
                    )
                    .then_some(Role::UpdateRef)
                }
            }
        }
    }
}

pub(super) struct Writer<'a> {
    stage: &'a Path,
    role: Role,
    target: &'a Target,
}

impl Writer<'_> {
    pub(super) fn checkout(&self) -> bool {
        matches!(self.target, Target::Checkout { .. })
    }

    pub(super) fn permits(&self, path: &Path) -> bool {
        let Ok(path) = path.strip_prefix(self.stage) else {
            return false;
        };
        if path.as_os_str().is_empty() {
            return false;
        }
        match self.role {
            Role::Clone | Role::Checkout => true,
            Role::PinFetch => path == Path::new(".git/FETCH_HEAD"),
            Role::Maintenance => {
                path == Path::new(if self.checkout() {
                    ".git/objects/maintenance.lock"
                } else {
                    "objects/maintenance.lock"
                })
            }
            Role::Http => {
                fanout_object(path, ".git/objects")
                    || path.starts_with(".git/refs")
                    || path == Path::new(".git/packed-refs.lock")
            }
            Role::Fetch | Role::UpdateRef => {
                let Target::Projection { reference, .. } = self.target else {
                    return false;
                };
                reference.starts_with(path)
                    || path.as_os_str().as_encoded_bytes().strip_suffix(b".lock")
                        == Some(reference.as_os_str().as_encoded_bytes())
                    || path.strip_prefix("logs").is_ok_and(|rest| {
                        !rest.as_os_str().is_empty() && reference.starts_with(rest)
                    })
            }
            Role::Unpack => fanout_object(path, "objects"),
            _ => false,
        }
    }
}

fn fanout_object(path: &Path, prefix: &str) -> bool {
    let Ok(tail) = path.strip_prefix(prefix) else {
        return false;
    };
    let mut parts = tail.components();
    let Some(Component::Normal(fanout)) = parts.next() else {
        return false;
    };
    let fanout = fanout.as_encoded_bytes();
    fanout.len() == 2 && fanout.iter().all(u8::is_ascii_hexdigit) && parts.nth(1).is_none()
}

fn pack_header(raw: &str) -> bool {
    raw.strip_prefix(r#""--pack_header="#)
        .and_then(|raw| raw.strip_suffix('"'))
        .and_then(|raw| raw.split_once(','))
        .is_some_and(|(version, count)| {
            matches!(version, "2" | "3") && count.parse::<u32>().is_ok()
        })
}

fn maintenance(argv: &[&str], quiet: bool) -> bool {
    let flag = if quiet { "--quiet" } else { "--no-quiet" };
    strings(argv, &["maintenance", "run", "--auto", flag, "--detach"])
        || strings(argv, &["maintenance", "run", "--auto", flag])
}

fn stage_leaf(leaf: &OsStr) -> bool {
    leaf.to_str()
        .and_then(|s| s.strip_prefix(".submodule-"))
        .and_then(|s| s.strip_suffix(".tmp"))
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .is_some_and(|id| id.get_version_num() == 7)
}
