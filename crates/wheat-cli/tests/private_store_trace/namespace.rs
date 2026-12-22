//! Replay fixture symlinks in syscall order, not using the post-command filesystem.
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs, io,
    path::{Component, Path, PathBuf},
};

use super::{descriptor_path, normalize, quoted_path};

#[derive(Default)]
pub(crate) struct Namespace {
    links: HashMap<PathBuf, PathBuf>,
}

impl Namespace {
    pub(crate) fn links(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.links
            .iter()
            .map(|(path, target)| (path.as_path(), target.as_path()))
    }

    pub(crate) fn from_links(links: impl IntoIterator<Item = (PathBuf, PathBuf)>) -> Self {
        Self {
            links: links.into_iter().collect(),
        }
    }

    pub(crate) fn snapshot(root: &Path) -> io::Result<Self> {
        let mut namespace = Self::default();
        let mut pending = vec![root.to_owned()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_symlink() {
                    let path = entry.path();
                    namespace.links.insert(path.clone(), fs::read_link(path)?);
                } else if kind.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        Ok(namespace)
    }

    pub(super) fn resolve(
        &self,
        base: &Path,
        spelling: &Path,
        follow_leaf: bool,
    ) -> Option<PathBuf> {
        let mut out = if spelling.is_absolute() {
            PathBuf::new()
        } else {
            base.to_owned()
        };
        let mut traversals = 0;
        self.resolve_into(&mut out, spelling, follow_leaf, &mut traversals)
            .then_some(out)
    }

    fn resolve_into(
        &self,
        out: &mut PathBuf,
        path: &Path,
        follow_leaf: bool,
        traversals: &mut usize,
    ) -> bool {
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            match part {
                Component::ParentDir => {
                    out.pop();
                }
                Component::CurDir => {}
                part => {
                    out.push(part.as_os_str());
                    if (follow_leaf || parts.peek().is_some())
                        && let Some(target) = self.links.get(out)
                    {
                        *traversals += 1;
                        if *traversals > 40 {
                            return false;
                        }
                        out.pop();
                        if !self.resolve_into(out, target, true, traversals) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    pub(super) fn observe(
        &mut self,
        cwd: &Path,
        call: &str,
        args: &[&str],
        result: &str,
    ) -> Result<(), String> {
        if result != "0" {
            return Ok(());
        }
        let resolve = |namespace: &Self, path: usize, fd: Option<usize>, follow| {
            let raw = quoted_path(args[path])?;
            let base = fd.map(|i| descriptor_path(args[i])).transpose()?.flatten();
            let base = base.as_deref().unwrap_or(cwd);
            Ok::<_, String>(
                namespace
                    .resolve(base, &raw, follow)
                    .unwrap_or_else(|| normalize(&base.join(raw))),
            )
        };
        match call {
            "symlink" | "symlinkat" => {
                let destination = if call == "symlink" {
                    resolve(self, 1, None, false)?
                } else {
                    resolve(self, 2, Some(1), false)?
                };
                self.links.insert(destination, quoted_path(args[0])?);
            }
            "unlink" | "unlinkat" => {
                if args.get(1) == Some(&"NULL") {
                    return Ok(());
                }
                let path = if call == "unlink" {
                    resolve(self, 0, None, false)?
                } else {
                    resolve(self, 1, Some(0), false)?
                };
                self.links.remove(&path);
            }
            "link" | "linkat" | "rename" | "renameat" | "renameat2" if !self.links.is_empty() => {
                // AT_EMPTY_PATH (linking an unnamed temporary) cannot be a symlink
                // produced by these fixtures. An absolute/no-dirfd link is ordinary.
                if call == "linkat" && args[1] == r#""""# {
                    return Ok(());
                }
                let at = !matches!(call, "link" | "rename");
                let follow = call == "linkat" && args[4].contains("AT_SYMLINK_FOLLOW");
                let src = resolve(self, usize::from(at), at.then_some(0), follow)?;
                let dst = resolve(self, if at { 3 } else { 1 }, at.then_some(2), false)?;
                if src == dst {
                    return Ok(());
                }
                if matches!(call, "link" | "linkat") {
                    if let Some(target) = self.links.get(&src).cloned() {
                        self.links.insert(dst, target);
                    }
                } else if self
                    .links
                    .keys()
                    .any(|path| path.starts_with(&src) || path.starts_with(&dst))
                {
                    let exchange = call == "renameat2" && args[4].contains("RENAME_EXCHANGE");
                    self.links = self
                        .links
                        .drain()
                        .filter_map(|(path, target)| {
                            let path = if let Ok(tail) = path.strip_prefix(&src) {
                                with_tail(&dst, tail)
                            } else if let Ok(tail) = path.strip_prefix(&dst) {
                                if !exchange {
                                    return None;
                                }
                                with_tail(&src, tail)
                            } else {
                                path
                            };
                            Some((path, target))
                        })
                        .collect();
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn with_tail(path: &Path, tail: &Path) -> PathBuf {
    if tail.as_os_str() == OsStr::new("") {
        path.to_owned()
    } else {
        path.join(tail)
    }
}
