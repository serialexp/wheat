//! Fixture-only provenance for the external Git checkout handoff.
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Path, PathBuf},
};

use super::{descriptor_path, quoted_path, split_args};

pub(crate) struct Tools {
    pub(crate) launcher: PathBuf,
    pub(crate) installed: Option<PathBuf>,
    pub(crate) dispatcher: Option<PathBuf>,
    pub(crate) http: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Wheat,
    Child,
    Clone,
    Checkout,
    HttpDispatch,
    Http,
}

#[derive(Clone, Copy)]
struct Task {
    role: Role,
    stage: Option<usize>,
    parent: Option<u32>,
}

pub(super) struct Checkout<'a> {
    wheat: &'a Path,
    control: &'a Path,
    tools: &'a Tools,
    tasks: HashMap<u32, Task>,
    parents: HashSet<PathBuf>,
    stages: Vec<PathBuf>,
    live: HashSet<usize>,
    saw_root: bool,
}

impl<'a> Checkout<'a> {
    pub(super) fn new(wheat: &'a Path, control: &'a Path, tools: &'a Tools) -> Self {
        Self {
            wheat,
            control,
            tools,
            tasks: HashMap::new(),
            parents: HashSet::new(),
            stages: Vec::new(),
            live: HashSet::new(),
            saw_root: false,
        }
    }

    pub(super) fn exit(&mut self, pid: &str) {
        if let Ok(pid) = pid.parse::<u32>() {
            self.tasks.remove(&pid);
        }
    }

    pub(super) fn writer_stage(&self, pid: &str) -> Option<&Path> {
        let task = self.tasks.get(&pid.parse::<u32>().ok()?)?;
        if !matches!(task.role, Role::Clone | Role::Checkout | Role::Http) {
            return None;
        }
        let index = task.stage?;
        self.live
            .contains(&index)
            .then(|| self.stages[index].as_path())
    }

    pub(super) fn observe(
        &mut self,
        pid: &str,
        call: &str,
        arguments: &str,
        result: &str,
    ) -> Result<(), String> {
        let value = result.split_whitespace().next().unwrap_or_default();
        if value == "-1" {
            return Ok(());
        }
        let pid = pid.parse::<u32>().map_err(|e| e.to_string())?;
        let task = self.tasks.get(&pid).copied();
        match call {
            "clone" | "clone3" | "fork" | "vfork" => {
                if let (Some(_), Some(child)) =
                    (task, value.parse::<u32>().ok().filter(|id| *id != 0))
                {
                    // Child may run before the resumed fork is printed. Never
                    // overwrite evidence already seen for a child in that case.
                    self.tasks.entry(child).or_insert(Task {
                        role: Role::Child,
                        stage: None,
                        parent: Some(pid),
                    });
                }
            }
            "execve" | "execveat" if value == "0" => {
                let args = split_args(arguments)?;
                let executable = if call == "execve" {
                    Some(quoted_path(args[0])?)
                } else {
                    None
                };
                let mut next = None;
                if !self.saw_root {
                    self.saw_root = true;
                    if executable.as_deref() == Some(self.wheat) {
                        next = Some(Task {
                            role: Role::Wheat,
                            stage: None,
                            parent: None,
                        });
                    }
                } else if let (Some(mut task), Some(exe)) = (task, executable) {
                    let argv = args
                        .get(1)
                        .and_then(|args| args.strip_prefix('['))
                        .and_then(|s| s.strip_suffix(']'));
                    let canonical = exe.canonicalize().ok();
                    let is = |expected: Option<&Path>| {
                        canonical
                            .as_deref()
                            .is_some_and(|path| Some(path) == expected)
                    };
                    let launcher = is(Some(&self.tools.launcher));
                    let installed_git = is(self.tools.installed.as_deref());
                    if let Some(argv) = argv {
                        let argv = split_args(argv)?;
                        let operation = argv
                            .get(1..)
                            .unwrap_or_default()
                            .chunks_exact(2)
                            .take_while(|pair| pair[0] == r#""-c""#)
                            .count()
                            * 2
                            + 1;
                        let verb = argv.get(operation).copied();
                        let parent = task.parent.and_then(|pid| self.tasks.get(&pid));
                        if task.role == Role::Child
                            && task.stage.is_some()
                            && parent.is_some_and(|p| p.role == Role::Wheat)
                            && (launcher || installed_git)
                        {
                            next = match verb {
                                Some(r#""clone""#) if argv.last() == Some(&r#"".""#) => {
                                    Some(Role::Clone)
                                }
                                Some(r#""checkout""#) if argv.contains(&r#""--detach""#) => {
                                    Some(Role::Checkout)
                                }
                                _ => None,
                            }
                            .map(|role| {
                                task.role = role;
                                task
                            });
                        } else if matches!(task.role, Role::Clone | Role::Checkout)
                            && installed_git
                            && ((task.role == Role::Clone
                                && verb == Some(r#""clone""#)
                                && argv.last() == Some(&r#"".""#))
                                || (task.role == Role::Checkout
                                    && verb == Some(r#""checkout""#)
                                    && argv.contains(&r#""--detach""#)))
                        {
                            // The fixture's PATH entry may be a packaging wrapper.
                            next = Some(task);
                        } else if task.role == Role::Child
                            && parent.is_some_and(|p| p.role == Role::Clone)
                            && verb == Some(r#""remote-http""#)
                            && (is(self.tools.dispatcher.as_deref()) || installed_git)
                        {
                            let parent = parent.unwrap();
                            next = Some(Task {
                                role: Role::HttpDispatch,
                                stage: parent.stage,
                                ..task
                            });
                        } else if task.role == Role::Child
                            && parent
                                .is_some_and(|p| matches!(p.role, Role::Clone | Role::HttpDispatch))
                            && is(self.tools.http.as_deref())
                        {
                            let parent = parent.unwrap();
                            next = Some(Task {
                                role: Role::Http,
                                stage: parent.stage,
                                ..task
                            });
                        }
                    }
                }
                if let Some(next) = next {
                    self.tasks.insert(pid, next);
                } else {
                    self.tasks.insert(
                        pid,
                        Task {
                            role: Role::Child,
                            stage: None,
                            parent: None,
                        },
                    );
                }
            }
            "chdir" if value == "0" => {
                if let Some(task) = self
                    .tasks
                    .get_mut(&pid)
                    .filter(|task| task.role == Role::Child)
                {
                    task.stage = None;
                }
            }
            "fchdir" if value == "0" => {
                if let Some(task) = self
                    .tasks
                    .get_mut(&pid)
                    .filter(|task| task.role == Role::Child)
                {
                    task.stage = descriptor_path(arguments)?.and_then(|path| {
                        (!arguments.starts_with("AT_FDCWD")).then_some(())?;
                        self.live.iter().copied().find(|&i| self.stages[i] == path)
                    });
                }
            }
            "mkdirat" if value == "0" && task.is_some_and(|t| t.role == Role::Wheat) => {
                let args = split_args(arguments)?;
                if args[0].starts_with("AT_FDCWD") {
                    return Ok(());
                }
                let Some(parent) = descriptor_path(args[0])? else {
                    return Ok(());
                };
                let leaf = quoted_path(args[1])?;
                if parent == self.control && args[2] == "0700" && stage_leaf(leaf.as_os_str()) {
                    self.parents.insert(parent.join(leaf));
                } else if leaf == Path::new("checkout") && self.parents.remove(&parent) {
                    self.live.insert(self.stages.len());
                    self.stages.push(parent.join(leaf));
                }
            }
            "renameat" | "renameat2" | "unlinkat" if value == "0" => {
                let args = split_args(arguments)?;
                for pair in args
                    .chunks_exact(2)
                    .take(if call == "unlinkat" { 1 } else { 2 })
                {
                    if let Some(parent) = descriptor_path(pair[0])? {
                        let path = parent.join(quoted_path(pair[1])?);
                        self.live.retain(|&i| !self.stages[i].starts_with(&path));
                        self.parents.remove(&path);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn stage_leaf(leaf: &OsStr) -> bool {
    leaf.to_str()
        .and_then(|s| s.strip_prefix(".submodule-"))
        .and_then(|s| s.strip_suffix(".tmp"))
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .is_some_and(|id| id.get_version_num() == 7)
}
