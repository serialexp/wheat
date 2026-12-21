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
    fs::File,
    io::{self, Read},
    path::Path,
};

use anyhow::Context as _;
use wheat_ignore::stack::{IgnoreMatch, IgnoreStack};

use crate::sys::{self, EntryKind, OpenFile};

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
    let root = sys::open_directory(workspace_root)
        .with_context(|| format!("open workspace {}", workspace_root.display()))?;
    walk_below_in(
        &root,
        workspace_root,
        tracked_paths,
        submodules,
        ignore_stack,
        limits,
        directory,
    )
}

pub(crate) fn walk_below_in(
    root: &File,
    workspace_root: &Path,
    tracked_paths: &BTreeSet<String>,
    submodules: &BTreeSet<String>,
    ignore_stack: &mut IgnoreStack,
    limits: WalkLimits,
    directory: &str,
) -> anyhow::Result<Option<WorkspaceWalkResult>> {
    if !directory.is_empty() {
        crate::materialization::validate_path(directory)
            .with_context(|| format!("invalid workspace directory {directory:?}"))?;
    }
    let tracked_dirs = tracked_directory_prefixes(tracked_paths);
    let mut state = WalkState {
        workspace_root,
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
    push_rules(ignore_stack, root, workspace_root, "")?;
    let mut entered = 1;
    let mut current = None;
    let mut prefix = String::new();
    let mut depth = 0;
    let mut ignored = false;
    let walked = (|| -> anyhow::Result<()> {
        for component in directory.split_terminator('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            if is_git_control(component)
                || ignore_stack.is_ignored(&prefix, true).is_ignored()
                || state.submodules.contains(&prefix)
            {
                ignored = true;
                break;
            }
            depth += 1;
            if depth > state.limits.max_depth {
                state.truncated = true;
                return Ok(());
            }
            let dir = open_child(current.as_ref().unwrap_or(root), component, &prefix)?;
            if has_git_control(&dir, &prefix)? {
                ignored = true;
                break;
            }
            push_rules(ignore_stack, &dir, workspace_root, &prefix)?;
            current = Some(dir);
            entered += 1;
        }
        if !ignored {
            let dir = current.as_ref().unwrap_or(root);
            walk_directory(dir, &prefix, depth, ignore_stack, &mut state, None)?;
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

fn open_child(parent: &File, name: &str, relative_path: &str) -> anyhow::Result<File> {
    sys::open_directory_at(parent, name)
        .with_context(|| format!("open workspace directory {relative_path:?}"))
}

pub(crate) fn has_git_control(directory: &File, relative_path: &str) -> anyhow::Result<bool> {
    sys::entry_kind_at(directory, ".git")
        .map(|kind| kind.is_some())
        .with_context(|| format!("inspect Git control entry in {relative_path:?}"))
}

fn push_rules(
    stack: &mut IgnoreStack,
    directory: &File,
    workspace_root: &Path,
    prefix: &str,
) -> anyhow::Result<()> {
    stack.push_directory(
        || workspace_root.join(prefix),
        |name| {
            read_ignore_at(directory, name).with_context(|| {
                format!(
                    "read ignore file {}",
                    workspace_root.join(prefix).join(name).display()
                )
            })
        },
    )
}

fn read_ignore_at(directory: &File, name: &str) -> io::Result<Option<String>> {
    match sys::entry_kind_at(directory, name)? {
        None => return Ok(None),
        Some(EntryKind::Regular) => {}
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular file",
            ));
        }
    }
    // The no-follow, nonblocking open protects against replacement between
    // inspection and open. Check the object actually opened before reading it.
    let mut file = sys::open_file_at(directory, name, OpenFile::READ)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(Some(content))
}

/// Mutable walk state shared across recursive calls.
struct WalkState<'a> {
    workspace_root: &'a Path,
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
    relative_path: String,
    /// Where in [`WalkState::untracked`] the walk listed it, if it did (a tracked
    /// directory is not listed), so it can be relisted as a nested repository.
    listed_at: Option<usize>,
}

type DirectoryListing = Vec<(String, bool)>;

/// Recursively walk an open directory, keeping parent descriptors and rules alive.
fn walk_directory(
    directory: &File,
    prefix: &str,
    depth: usize,
    ignore_stack: &mut IgnoreStack,
    state: &mut WalkState<'_>,
    entries: Option<DirectoryListing>,
) -> anyhow::Result<()> {
    if state.truncated {
        return Ok(());
    }

    state.directories_visited += 1;
    if state.directories_visited > state.limits.max_directories {
        state.truncated = true;
        return Ok(());
    }

    let entries = match entries {
        Some(entries) => entries,
        None => {
            let (entries, truncated) = read_dir_sorted(
                directory,
                prefix,
                state.limits.max_entries - state.entries_visited,
            )?;
            if truncated {
                state.truncated = true;
                return Ok(());
            }
            entries
        }
    };
    state.entries_visited += entries.len();
    let mut subdirs = Vec::new();
    for (name, is_directory) in entries {
        let git_control = is_git_control(&name);
        let relative_path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if is_directory {
            if state.submodules.contains(&relative_path) {
                // A tracked submodule's checkout: the scan compares the commit it holds.
                continue;
            }
            let ignored = git_control || ignore_stack.is_ignored(&relative_path, true).is_ignored();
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
                    relative_path,
                    listed_at,
                });
            }
        } else {
            if state.tracked_paths.contains(&relative_path) {
                continue;
            }
            let classification = if git_control {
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
        if child_depth > state.limits.max_depth
            || state.directories_visited == state.limits.max_directories
        {
            state.truncated = true;
            break;
        }
        let name = subdir
            .relative_path
            .rsplit('/')
            .next()
            .expect("nonempty path");
        let child = open_child(directory, name, &subdir.relative_path)?;
        let (entries, truncated) = read_dir_sorted(
            &child,
            &subdir.relative_path,
            state.limits.max_entries - state.entries_visited,
        )?;
        if entries.iter().any(|(name, _)| is_git_control(name)) {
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
        // A partial listing cannot tell whether this is a nested checkout.
        if truncated {
            state.truncated = true;
            break;
        }
        push_rules(
            ignore_stack,
            &child,
            state.workspace_root,
            &subdir.relative_path,
        )?;
        let walked = walk_directory(
            &child,
            &subdir.relative_path,
            child_depth,
            ignore_stack,
            state,
            Some(entries),
        );
        ignore_stack.pop_directory();
        walked?;
    }
    Ok(())
}

/// Read a bounded directory listing in name order.
fn read_dir_sorted(
    directory: &File,
    prefix: &str,
    remaining: usize,
) -> anyhow::Result<(DirectoryListing, bool)> {
    let mut entries = Vec::new();
    let mut truncated = false;
    sys::visit_workspace_directory(directory, |name, is_directory| {
        if entries.len() == remaining {
            truncated = true;
            return false;
        }
        entries.push((name.to_owned(), is_directory));
        true
    })
    .with_context(|| format!("list workspace directory {prefix:?}"))?;
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok((entries, truncated))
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
    fn unreadable_wheatignore_does_not_fall_back_to_gitignore() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".wheatignore"), b"\xff").unwrap();
        std::fs::write(root.path().join(".gitignore"), b"ignored\n").unwrap();
        let tracked = BTreeSet::new();
        let mut ignore = IgnoreStack::new(None, &[]);
        let error = walk_workspace(
            root.path(),
            &tracked,
            &tracked,
            &mut ignore,
            WalkLimits::default(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains(".wheatignore"));
        assert!(ignore.gitignore_fallbacks().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn scoped_walk_does_not_descend_through_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("outside"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("sub")).unwrap();
        let tracked = BTreeSet::new();
        let mut ignore = IgnoreStack::new(None, &[]);
        assert!(
            walk_below(
                root.path(),
                &tracked,
                &tracked,
                &mut ignore,
                WalkLimits::default(),
                "sub"
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_renamed_root_keeps_its_walk_and_ignore_rules() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/.wheatignore"), "item\n").unwrap();
        std::fs::write(root.join("sub/item"), "original\n").unwrap();
        let opened = sys::open_directory(&root).unwrap();
        std::fs::rename(&root, temp.path().join("moved")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/replacement"), "replacement\n").unwrap();
        let tracked = BTreeSet::new();
        let mut ignore = IgnoreStack::new(None, &[]);
        let walk = walk_below_in(
            &opened,
            &root,
            &tracked,
            &tracked,
            &mut ignore,
            WalkLimits::default(),
            "",
        )
        .unwrap()
        .unwrap();
        assert!(walk.untracked.iter().any(|entry| entry.path == "sub/item"
            && entry.classification == UntrackedClassification::Ignored));
        assert!(
            !walk
                .untracked
                .iter()
                .any(|entry| entry.path.ends_with("replacement"))
        );
    }

    #[test]
    fn scoped_walk_rejects_invalid_components_before_reading_rules() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join(".wheatignore"), b"\xff").unwrap();
        let tracked = BTreeSet::new();
        let mut ignore = IgnoreStack::new(None, &[]);
        for directory in ["..", "../sibling", ".", "/sibling", "sub//nested", "sub/"] {
            let error = walk_below(
                &root,
                &tracked,
                &tracked,
                &mut ignore,
                WalkLimits::default(),
                directory,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("invalid workspace directory"),
                "{directory:?}: {error:#}"
            );
        }
    }

    #[test]
    fn a_wide_listing_respects_the_walk_limit() {
        let root = tempfile::tempdir().unwrap();
        for i in 0..10 {
            std::fs::write(root.path().join(i.to_string()), "file").unwrap();
        }
        let tracked = BTreeSet::new();
        let mut ignore = IgnoreStack::new(None, &[]);
        let result = walk_workspace(
            root.path(),
            &tracked,
            &tracked,
            &mut ignore,
            WalkLimits {
                max_entries: 3,
                ..WalkLimits::default()
            },
        )
        .unwrap();
        assert!(result.truncated);
        assert!(result.untracked.len() <= 3);
    }

    #[test]
    fn empty_tracked_paths() {
        let tracked = BTreeSet::new();
        let dirs = tracked_directory_prefixes(&tracked);
        assert_eq!(dirs.len(), 1);
        assert!(dirs.contains(""));
    }
}
