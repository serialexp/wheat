//! Bounded workspace directory traversal for untracked file discovery.
//!
//! Walks the physical workspace directory tree, classifies each entry as
//! tracked (already in the Merkle tree), untracked, or ignored, and prunes
//! ignored directories to avoid descending into build outputs and dependency
//! caches.
//!
//! A directory below the root holding a `.git` directory or file is another Git
//! repository's checkout, and the walk never enters it: a tracked Git submodule is the
//! scan's to compare, and any other nested repository is reported as
//! [`UntrackedClassification::NestedRepository`] so it is not silently skipped.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use wheat_ignore::stack::{IgnoreMatch, IgnoreStack};

/// Configuration bounds for the workspace walk.
#[derive(Clone, Debug)]
pub struct WalkLimits {
    pub max_entries: usize,
    pub max_directories: usize,
    pub max_depth: usize,
}

impl Default for WalkLimits {
    fn default() -> Self {
        Self {
            max_entries: 500_000,
            max_directories: 50_000,
            max_depth: 64,
        }
    }
}

/// Classification of a physical workspace entry not in the tracked tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UntrackedClassification {
    Untracked,
    Ignored,
    /// A directory holding another Git repository (a `.git` directory or file) that is
    /// not a tracked submodule. Its files are never added to this repository.
    NestedRepository,
}

/// One untracked or ignored entry discovered during the workspace walk.
#[derive(Clone, Debug)]
pub struct UntrackedEntry {
    pub path: String,
    pub classification: UntrackedClassification,
    pub is_directory: bool,
}

/// Result of a workspace-wide directory walk.
#[derive(Clone, Debug)]
pub struct WorkspaceWalkResult {
    pub untracked: Vec<UntrackedEntry>,
    pub gitignore_fallback_used: bool,
    pub truncated: bool,
}

/// Build a set of tracked directory prefixes from tracked paths.
///
/// For a tracked path like `"src/lib/foo.rs"`, this produces `""`, `"src"`,
/// and `"src/lib"` — directories that contain tracked content and should be
/// descended into even though they're not tracked files themselves.
fn tracked_directory_prefixes(tracked_paths: &BTreeSet<String>) -> BTreeSet<String> {
    let mut dirs = BTreeSet::new();
    dirs.insert(String::new()); // The workspace root is always "tracked".
    for path in tracked_paths {
        let mut prefix = String::new();
        for (i, component) in path.split('/').enumerate() {
            if i > 0 {
                prefix.push('/');
            }
            prefix.push_str(component);
            // Don't add the final component (the file itself).
            if prefix.len() < path.len() {
                dirs.insert(prefix.clone());
            }
        }
    }
    dirs
}

/// Walk the workspace directory tree and classify untracked entries.
///
/// `tracked_paths` is every tracked path, and `submodules` those of them that are Git
/// submodules: directories in the workspace, which the walk never enters.
pub fn walk_workspace(
    workspace_root: &Path,
    tracked_paths: &BTreeSet<String>,
    submodules: &BTreeSet<String>,
    ignore_stack: &mut IgnoreStack,
    limits: WalkLimits,
) -> anyhow::Result<WorkspaceWalkResult> {
    Ok(walk_below(
        workspace_root,
        tracked_paths,
        submodules,
        ignore_stack,
        limits,
        "",
    )?
    .expect("the workspace root is never ignored"))
}

/// Like [`walk_workspace`], for the entries below `directory` (a `/`-separated
/// repository path, `""` for the root) only, under the ignore rules of the directories
/// above it. `None` when the walk would never enter `directory`: it, or a directory
/// above it, is ignored or another repository's checkout.
pub fn walk_below(
    workspace_root: &Path,
    tracked_paths: &BTreeSet<String>,
    submodules: &BTreeSet<String>,
    ignore_stack: &mut IgnoreStack,
    limits: WalkLimits,
    directory: &str,
) -> anyhow::Result<Option<WorkspaceWalkResult>> {
    let tracked_dirs = tracked_directory_prefixes(tracked_paths);
    let mut state = WalkState {
        tracked_paths,
        submodules,
        tracked_dirs: &tracked_dirs,
        limits: &limits,
        entries_visited: 0,
        directories_visited: 0,
        untracked: Vec::new(),
        truncated: false,
    };

    // Enter each directory down to `directory` as the walk would, with the rules each
    // one adds, stopping where the walk would not go on.
    ignore_stack.push_directory(workspace_root);
    let mut entered = 1;
    let mut path = workspace_root.to_path_buf();
    let mut prefix = String::new();
    let mut depth = 0;
    let mut ignored = false;
    let walked = (|| -> anyhow::Result<()> {
        for component in directory.split('/').filter(|part| !part.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            path.push(component);
            if (!state.tracked_dirs.contains(&prefix)
                && (is_git_control(component)
                    || ignore_stack.is_ignored(&prefix, true).is_ignored()))
                || state.submodules.contains(&prefix)
                || is_nested_repository(&path)?
            {
                ignored = true;
                break;
            }
            ignore_stack.push_directory(&path);
            entered += 1;
            depth += 1;
        }
        if !ignored {
            let entries = read_dir_sorted(&path)?;
            walk_directory(&prefix, depth, entries, ignore_stack, &mut state)?;
        }
        Ok(())
    })();
    for _ in 0..entered {
        ignore_stack.pop_directory();
    }
    walked?;
    if ignored {
        return Ok(None);
    }

    Ok(Some(WorkspaceWalkResult {
        untracked: {
            state.untracked.sort_by(|a, b| a.path.cmp(&b.path));
            state.untracked
        },
        gitignore_fallback_used: !ignore_stack.gitignore_fallbacks().is_empty(),
        truncated: state.truncated,
    }))
}

/// Whether an entry named `name` is Git's own: a repository's `.git` directory, or the
/// `.git` file a worktree or submodule has instead. Like Git, the walk never lists
/// what is inside one as untracked, in any letter case (see [`crate::dot_git`]).
fn is_git_control(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git")
}

/// Whether the directory at `path` is the checkout of another Git repository: it
/// holds a `.git` directory, or the `.git` file a submodule or worktree has instead.
/// Inspection failures are reported rather than presented as a nested checkout.
///
/// Only for the directories [`walk_below`] passes through on its way down; the walk
/// itself tells a nested repository from its own listing ([`lists_git_control`]), so
/// it costs no stat per directory.
fn is_nested_repository(path: &Path) -> anyhow::Result<bool> {
    wheat_git::submodule::has_git_control(path)
        .with_context(|| format!("inspect Git control entry in {}", path.display()))
}

/// Whether a directory listing holds a `.git` entry, which makes the directory another
/// repository's checkout. Matched in any letter case, as the walk treats `.git` itself.
fn lists_git_control(entries: &[std::fs::DirEntry]) -> bool {
    entries
        .iter()
        .any(|entry| entry.file_name().to_str().is_some_and(is_git_control))
}

/// Mutable walk state shared across recursive calls.
struct WalkState<'a> {
    tracked_paths: &'a BTreeSet<String>,
    submodules: &'a BTreeSet<String>,
    tracked_dirs: &'a BTreeSet<String>,
    limits: &'a WalkLimits,
    entries_visited: usize,
    directories_visited: usize,
    untracked: Vec<UntrackedEntry>,
    truncated: bool,
}

/// A subdirectory [`walk_directory`] enters once it has listed its own directory.
struct Subdirectory {
    path: PathBuf,
    relative_path: String,
    /// Where in [`WalkState::untracked`] the walk listed it, if it did (a tracked
    /// directory is not listed), so it can be relisted as a nested repository.
    listed_at: Option<usize>,
}

/// Recursively walk the directory at `prefix`, whose sorted `entries` the caller has read,
/// keeping parent ignore rules alive on the call stack.
fn walk_directory(
    prefix: &String,
    depth: usize,
    entries: Vec<std::fs::DirEntry>,
    ignore_stack: &mut IgnoreStack,
    state: &mut WalkState<'_>,
) -> anyhow::Result<()> {
    if state.truncated {
        return Ok(());
    }

    state.directories_visited += 1;
    if state.directories_visited > state.limits.max_directories {
        state.truncated = true;
        return Ok(());
    }

    // Collect subdirectories to recurse into after processing all entries.
    let mut subdirs: Vec<Subdirectory> = Vec::new();

    for entry in &entries {
        if state.truncated {
            break;
        }

        state.entries_visited += 1;
        if state.entries_visited > state.limits.max_entries {
            state.truncated = true;
            break;
        }

        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(_) => continue,
        };

        let relative_path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };

        // The type the directory listing gives (a stat only where the filesystem
        // gives none). It does not follow links, so a symlink is never a directory
        // here, whatever it points at: like Git, the walk lists it as one entry,
        // matches it against ignore rules as a file (`dir/` rules do not apply), and
        // does not descend through it.
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect workspace entry {relative_path:?}"))?;

        if file_type.is_dir() {
            if state.submodules.contains(&relative_path) {
                // A tracked submodule's checkout: the scan compares the commit it holds.
                continue;
            }
            let ignored =
                is_git_control(&name) || ignore_stack.is_ignored(&relative_path, true).is_ignored();
            if ignored {
                // Prune: don't descend into ignored directories.
                if !state.tracked_dirs.contains(&relative_path) {
                    state.untracked.push(UntrackedEntry {
                        path: relative_path,
                        classification: UntrackedClassification::Ignored,
                        is_directory: true,
                    });
                }
            } else {
                let listed_at = (!state.tracked_dirs.contains(&relative_path)).then(|| {
                    state.untracked.push(UntrackedEntry {
                        path: relative_path.clone(),
                        classification: UntrackedClassification::Untracked,
                        is_directory: true,
                    });
                    state.untracked.len() - 1
                });
                subdirs.push(Subdirectory {
                    path: entry.path(),
                    relative_path,
                    listed_at,
                });
            }
        } else {
            if state.tracked_paths.contains(&relative_path) {
                continue;
            }
            let classification = if is_git_control(&name) {
                UntrackedClassification::Ignored
            } else {
                match ignore_stack.is_ignored(&relative_path, false) {
                    IgnoreMatch::Ignored { .. } => UntrackedClassification::Ignored,
                    _ => UntrackedClassification::Untracked,
                }
            };
            state.untracked.push(UntrackedEntry {
                path: relative_path,
                classification,
                is_directory: false,
            });
        }
    }

    // Recurse into subdirectories. Parent ignore rules remain on the stack
    // because we haven't returned from this function yet.
    for subdir in subdirs {
        if state.truncated {
            break;
        }
        let child_depth = depth + 1;
        if child_depth > state.limits.max_depth {
            state.truncated = true;
            break;
        }
        let entries = read_dir_sorted(&subdir.path)?;
        if lists_git_control(&entries) {
            // Another repository's checkout: listed as one entry, never entered.
            let nested = UntrackedEntry {
                path: subdir.relative_path,
                classification: UntrackedClassification::NestedRepository,
                is_directory: true,
            };
            match subdir.listed_at {
                Some(index) => state.untracked[index] = nested,
                None => state.untracked.push(nested),
            }
            continue;
        }
        ignore_stack.push_directory(&subdir.path);
        let walked = walk_directory(
            &subdir.relative_path,
            child_depth,
            entries,
            ignore_stack,
            state,
        );
        ignore_stack.pop_directory();
        walked?;
    }
    Ok(())
}

/// Read a directory and return its entries sorted by name.
fn read_dir_sorted(path: &Path) -> anyhow::Result<Vec<std::fs::DirEntry>> {
    let context = || format!("list workspace directory {}", path.display());
    let mut entries = std::fs::read_dir(path)
        .with_context(context)?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(context)?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_directory_prefixes_from_paths() {
        let mut tracked = BTreeSet::new();
        tracked.insert("src/lib/foo.rs".to_owned());
        tracked.insert("README.md".to_owned());
        tracked.insert("src/main.rs".to_owned());

        let dirs = tracked_directory_prefixes(&tracked);
        assert!(dirs.contains(""));
        assert!(dirs.contains("src"));
        assert!(dirs.contains("src/lib"));
        assert!(!dirs.contains("src/lib/foo.rs"));
        assert!(!dirs.contains("README.md"));
    }

    #[test]
    fn a_directory_open_failure_is_not_an_empty_walk() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("not-a-directory");
        std::fs::write(&file, b"file").unwrap();
        let tracked = BTreeSet::new();
        let mut ignore = IgnoreStack::new(None, &[]);
        let error = walk_workspace(
            &file,
            &tracked,
            &tracked,
            &mut ignore,
            WalkLimits::default(),
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotADirectory
        );
        assert!(
            walk_workspace(
                root.path(),
                &tracked,
                &tracked,
                &mut ignore,
                WalkLimits::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn empty_tracked_paths() {
        let tracked = BTreeSet::new();
        let dirs = tracked_directory_prefixes(&tracked);
        assert_eq!(dirs.len(), 1);
        assert!(dirs.contains(""));
    }
}
