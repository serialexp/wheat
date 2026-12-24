//! Tracked Git submodules in a workspace.
//!
//! A [`FileKind::GitSubmodule`](wheat_core::FileKind::GitSubmodule) entry is a
//! directory in the workspace: empty until the submodule is initialized, then a nested
//! Git checkout Wheat never reads files from. Its value is the commit that checkout
//! holds, so moving the checkout to another commit changes the entry, as in Git.

use std::{
    ffi::OsStr,
    fs::{File, Metadata},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use wheat_core::FileKind;
use wheat_git::submodule::{
    CheckoutHead, GitmoduleEntry, checkout_head, checkout_submodule, parse_gitmodules,
    resolve_submodule_url,
};
use wheat_store::MerkleTreeStore;

mod publication;
pub(crate) use publication::{PublicationIntent, recover_publication};

use crate::{
    discovery::resolve_context,
    local::{open, runtime},
    materialization::{self, WorkspaceLock},
    outcome::CliFailure,
    rewrite_transaction::StoreOperationGuard,
    sys::{self, verified_path},
    workspace_files::WorkspaceStats,
};

/// The file that says where each submodule comes from.
const GITMODULES: &str = ".gitmodules";

/// What `wheat submodule update` checks out.
#[derive(Debug, Default)]
pub struct UpdateRequest {
    /// Submodule paths to update; every submodule `.gitmodules` describes when empty.
    pub paths: Vec<String>,
    /// The superproject's URL, which relative submodule URLs resolve against.
    pub base_url: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct UpdateReport {
    pub submodules: Vec<SubmoduleReport>,
}

#[derive(Debug, Serialize)]
pub struct SubmoduleReport {
    pub path: String,
    /// The commit the materialized tree pins, in hex.
    pub commit: String,
    pub outcome: SubmoduleOutcome,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SubmoduleOutcome {
    /// Cloned from `url` and checked out at the pinned commit.
    CheckedOut { url: String },
    /// Already checked out at the pinned commit.
    Current,
    /// Checked out at another commit, which is left alone: moving a checkout the user
    /// may be working in is theirs to do.
    LeftAtOtherCommit { checked_out: String },
    /// `.gitmodules` has no entry for it, so nothing says where to clone it from. Such
    /// an orphan gitlink is never cloned.
    NotInGitmodules,
}

/// One submodule to check out, planned before anything is cloned.
struct Planned {
    path: String,
    commit: gix::ObjectId,
    action: Action,
}

enum Action {
    Clone {
        url: String,
        destination: Box<Destination>,
    },
    Report(SubmoduleOutcome),
}

/// Checks out the workspace's submodules at the commits its materialized tree pins,
/// as `git submodule update --init` does, from the `.gitmodules` in that tree. A
/// `.gitmodules` that fails validation refuses the whole update, and every checkout is
/// planned, and refused, before the first is cloned. The workspace stays locked
/// throughout, so materialization cannot move a submodule while it is being cloned.
pub fn update(
    workspace: &Path,
    explicit_store: Option<&Path>,
    request: &UpdateRequest,
) -> Result<UpdateReport> {
    let context = resolve_context(workspace, explicit_store)?;
    let local = open(&context.store_root)?;
    let _operation = StoreOperationGuard::acquire(&context.store_root, &local)?;
    let lock = WorkspaceLock::acquire(&context.root)?;
    let mut metadata = lock.read_metadata(&context.root)?;
    let runtime = runtime()?;
    runtime.block_on(materialization::recover_locked(
        &context.root,
        &lock,
        &local,
        &mut metadata,
    ))?;
    let tree = metadata
        .materialized
        .as_ref()
        .context("Wheat workspace has not been materialized")?
        .tree;
    let trees = MerkleTreeStore::new(&local.objects);

    let gitmodules = match runtime.block_on(trees.lookup_many(tree, &[GITMODULES]))?[0] {
        Some(value) if value.kind == FileKind::Regular => {
            let bytes = local
                .content
                .get_bounded(value.content, wheat_git::submodule::MAX_GITMODULES_BYTES)
                .context("read .gitmodules")?;
            parse_gitmodules(&bytes)
                .map_err(|error| CliFailure::invalid(format!("refusing .gitmodules: {error}")))?
        }
        Some(_) => return Err(CliFailure::invalid(".gitmodules is not a regular file")),
        None => Vec::new(),
    };
    let explicit = !request.paths.is_empty();
    let mut paths = if explicit {
        for path in &request.paths {
            materialization::validate_path(path)
                .map_err(|_| CliFailure::invalid(format!("invalid submodule path {path:?}")))?;
        }
        request.paths.clone()
    } else {
        gitmodules.iter().map(|entry| entry.path.clone()).collect()
    };
    paths.sort_unstable();
    paths.dedup();
    let lookups = paths.iter().map(String::as_str).collect::<Vec<_>>();
    let values = runtime.block_on(trees.lookup_many(tree, &lookups))?;

    let mut planned = Vec::with_capacity(paths.len());
    for (path, value) in paths.into_iter().zip(values) {
        let Some(value) = value.filter(|value| value.kind == FileKind::GitSubmodule) else {
            if explicit {
                return Err(CliFailure::invalid(format!(
                    "{path} is not a submodule in the materialized tree"
                )));
            }
            // Git, too, ignores a `.gitmodules` entry with no gitlink at its path.
            continue;
        };
        let commit = local
            .content
            .get_bounded(value.content, 32)
            .ok()
            .and_then(|bytes| gix::ObjectId::try_from(bytes.as_slice()).ok())
            .with_context(|| format!("submodule entry {path:?} is not a Git commit id"))?;
        let entry = gitmodules.iter().find(|entry| entry.path == path);
        let action = plan(lock.root(), &path, commit, entry, request)?;
        planned.push(Planned {
            path,
            commit,
            action,
        });
    }

    let mut submodules = Vec::with_capacity(planned.len());
    for Planned {
        path,
        commit,
        action,
    } in planned
    {
        let outcome = match action {
            Action::Report(outcome) => outcome,
            Action::Clone { url, destination } => {
                stage_and_publish(
                    &context.root,
                    &lock,
                    &metadata,
                    &path,
                    *destination,
                    &url,
                    commit,
                )
                .with_context(|| format!("check out submodule {path} from {url}"))?;
                SubmoduleOutcome::CheckedOut { url }
            }
        };
        submodules.push(SubmoduleReport {
            path,
            commit: commit.to_hex().to_string(),
            outcome,
        });
    }
    Ok(UpdateReport { submodules })
}

/// What updating the submodule at `path` does, from the workspace as it is.
fn plan(
    root: &File,
    path: &str,
    commit: gix::ObjectId,
    entry: Option<&GitmoduleEntry>,
    request: &UpdateRequest,
) -> Result<Action> {
    let Some(entry) = entry else {
        return Ok(Action::Report(SubmoduleOutcome::NotInGitmodules));
    };
    let refuse =
        |why: &str| CliFailure::invalid(format!("refusing to check out submodule {path}: {why}"));
    let (parent, name) = open_parent(root, path)?;
    let empty = match sys::entry_kind_at(&parent, name)? {
        None => None,
        Some(sys::EntryKind::Directory) => {
            let directory = sys::open_directory_at(&parent, name)
                .with_context(|| format!("open submodule directory {path}"))?;
            match checkout_head_in(&directory, path)? {
                CheckoutHead::Commit(found) if found == commit => {
                    return Ok(Action::Report(SubmoduleOutcome::Current));
                }
                CheckoutHead::Commit(found) => {
                    return Ok(Action::Report(SubmoduleOutcome::LeftAtOtherCommit {
                        checked_out: found.to_hex().to_string(),
                    }));
                }
                CheckoutHead::Unborn => {
                    return Err(refuse(
                        "it holds a Git repository with no commit checked out",
                    ));
                }
                CheckoutHead::NotACheckout => {
                    if !is_empty(&directory)? {
                        return Err(refuse("its directory is not empty"));
                    }
                    Some(directory.metadata()?)
                }
            }
        }
        Some(_) => return Err(refuse("a file or symlink is in its place")),
    };
    let url = resolve_submodule_url(&entry.url, request.base_url.as_deref())
        .map_err(|error| refuse(&error.to_string()))?;
    Ok(Action::Clone {
        url,
        destination: Box::new(Destination {
            parent: parent.metadata()?,
            empty,
        }),
    })
}

/// Only identities are retained across the plan: no descriptor per submodule.
struct Destination {
    parent: Metadata,
    empty: Option<Metadata>,
}

fn open_parent<'a>(root: &File, path: &'a str) -> Result<(File, &'a str)> {
    let (parents, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut parent = root.try_clone()?;
    for component in parents.split('/').filter(|_| !parents.is_empty()) {
        parent = sys::open_directory_at(&parent, component).with_context(|| {
            format!("open submodule parent for {path:?}: missing, not a directory, or a symlink")
        })?;
    }
    Ok((parent, name))
}

fn is_empty(directory: &File) -> std::io::Result<bool> {
    Ok(sys::read_open_directory(directory)?
        .next()
        .transpose()?
        .is_none())
}

fn stage_and_publish(
    workspace: &Path,
    lock: &WorkspaceLock,
    metadata: &crate::workspace_metadata::WorkspaceMetadata,
    path: &str,
    destination: Destination,
    url: &str,
    commit: gix::ObjectId,
) -> Result<()> {
    let control = lock.control();
    let id = uuid::Uuid::now_v7();
    let stage_name = publication::stage_name(id);
    let stage = sys::make_owned_directory_at(control, OsStr::new(&stage_name), 0o700)?;
    let mut preserve = false;
    let result = (|| {
        let checkout = sys::make_owned_directory_at(&stage, OsStr::new("checkout"), 0o755)?;
        checkout_submodule(url, &checkout, commit)?;
        let (parent, name) = open_parent(lock.root(), path).context("submodule parent changed")?;
        ensure!(
            sys::same_file(&destination.parent, &parent.metadata()?),
            "submodule parent changed during checkout"
        );
        let checkout_identity = checkout.metadata()?;
        ensure!(
            directory_matches(&stage, "checkout", &checkout_identity)?,
            "private checkout stage changed"
        );
        publication::install(
            workspace,
            lock,
            metadata,
            id,
            path,
            commit,
            &stage,
            &checkout,
            &parent,
            name,
            &destination,
            &checkout_identity,
            &mut preserve,
        )
    })();
    if preserve {
        return result
            .with_context(|| format!("retained pending submodule stage .wheat/{stage_name}"));
    }
    let cleanup = wheat_store::remove_staged_directory(control, OsStr::new(&stage_name), &stage);
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(()), Err(error)) => {
            Err(error).with_context(|| format!("clean private stage .wheat/{stage_name}"))
        }
        (Err(original), Err(cleanup)) => Err(original).context(format!(
            "could not clean private stage .wheat/{stage_name}: {cleanup}"
        )),
    }
}

// Rename uses the authenticated parent even if it moves after opening. We
// cannot roll back a successful rename through a changed namespace, but must
// not report a checkout at the intended path unless we can still observe it.
fn verify_publication(
    workspace: &Path,
    lock: &WorkspaceLock,
    path: &str,
    expected_parent: &Metadata,
    expected_checkout: &Metadata,
) -> Result<()> {
    let verify = || -> Result<()> {
        verified_path::verify_directory(lock.root(), workspace)?;
        let (parent, name) = open_parent(lock.root(), path)?;
        ensure!(
            sys::matches_file_identity(&parent, expected_parent)?,
            "submodule parent changed"
        );
        ensure!(
            directory_matches(&parent, name, expected_checkout)?,
            "published checkout changed"
        );
        Ok(())
    };
    verify()
        .context("submodule was published into its opened parent, but the workspace path changed")
}

fn directory_matches(parent: &File, name: &str, expected: &Metadata) -> Result<bool> {
    if sys::entry_kind_at(parent, name)? != Some(sys::EntryKind::Directory) {
        return Ok(false);
    }
    let directory = sys::open_directory_at(parent, name)?;
    Ok(sys::same_file(expected, &directory.metadata()?))
}

fn publish(
    stage: &File,
    checkout: &File,
    parent: &File,
    name: &str,
    empty: Option<&Metadata>,
    preserve: &mut bool,
) -> Result<()> {
    let Some(expected) = empty else {
        return sys::rename_at(stage, "checkout", parent, name, sys::Rename::NoReplace).context(
            "publish into vacant submodule path without replacement (target may have changed)",
        );
    };
    let verify_empty = |parent: &File, name: &str| -> Result<()> {
        ensure!(
            sys::entry_kind_at(parent, name)? == Some(sys::EntryKind::Directory),
            "submodule target changed during checkout"
        );
        let directory = sys::open_directory_at(parent, name)?;
        ensure!(
            sys::same_file(expected, &directory.metadata()?) && is_empty(&directory)?,
            "submodule target changed during checkout"
        );
        Ok(())
    };
    let checkout_identity = checkout.metadata()?;
    verify_empty(parent, name)?;
    sys::rename_at(stage, "checkout", parent, name, sys::Rename::Exchange)
        .context("cannot atomically exchange the empty submodule directory")?;
    // Never recursively clean a displaced entry. Only rmdir the exact empty
    // directory planned; if the exchange caught a racing change, put it back.
    *preserve = true;
    materialization::checkpoint("submodule-exchanged")?;
    let removed = verify_empty(stage, "checkout").and_then(|()| {
        sys::remove_directory_at(stage, "checkout")
            .context("displaced submodule directory is no longer empty")
    });
    if let Err(error) = removed {
        if directory_matches(parent, name, &checkout_identity)? {
            sys::rename_at(stage, "checkout", parent, name, sys::Rename::Exchange)
                .context("could not restore the displaced submodule entry")?;
            // If a second race changed the live path before the swap back,
            // it may have moved another user entry into the private stage.
            *preserve = !directory_matches(stage, "checkout", &checkout_identity)?;
            sys::sync_directory(parent)?;
            sys::sync_directory(stage)?;
        }
        return Err(error);
    }
    *preserve = false;
    Ok(())
}

/// The commit id checked out at the submodule directory `path`, as the raw bytes a
/// submodule entry holds; `None` when the directory is not a Git checkout or its
/// `HEAD` names no commit yet, which is the submodule not initialized.
pub fn checkout_commit(root: &Path, path: &str) -> Result<Option<Vec<u8>>> {
    let mut stats = WorkspaceStats::new(root)?;
    let Some(leaf) = stats.open_leaf(Path::new(path))? else {
        return Ok(None);
    };
    let Some(directory) = leaf.open_directory()? else {
        return Ok(None);
    };
    checkout_commit_in(&directory, path)
}

pub(crate) fn checkout_commit_in(directory: &File, path: &str) -> Result<Option<Vec<u8>>> {
    match checkout_head_in(directory, path)? {
        CheckoutHead::Commit(oid) => Ok(Some(oid.as_bytes().to_vec())),
        CheckoutHead::NotACheckout | CheckoutHead::Unborn => Ok(None),
    }
}

fn checkout_head_in(directory: &File, display: &str) -> Result<CheckoutHead> {
    let context = || format!("inspect the submodule checkout at {display}");
    if sys::entry_kind_at(directory, ".git")
        .with_context(context)?
        .is_none()
    {
        return Ok(CheckoutHead::NotACheckout);
    }
    // gix only accepts a pathname and may re-resolve it during this read-only
    // operation. Linked gitdirs/commondirs can intentionally point elsewhere.
    // Check the checkout identity on either side of that API boundary; this
    // does not sandbox gix or rule out transient replacement during its reads.
    let path = verified_path::verified_directory(directory).with_context(context)?;
    let head = checkout_head(&path);
    verified_path::verify_directory(directory, &path).with_context(context)?;
    head.with_context(context)
}

/// A submodule entry's pinned commit as hex, for display.
pub fn commit_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The raw commit id a submodule entry holds, from its 40- or 64-digit hex form.
pub fn parse_commit_hex(hex: &str) -> Result<Vec<u8>> {
    let digits = hex.as_bytes();
    if !matches!(digits.len(), 40 | 64) {
        bail!(
            "a submodule commit is 40 or 64 hex digits, not {}",
            digits.len()
        );
    }
    let digit = |byte: u8| -> Result<u8> {
        Ok(match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => bail!("a submodule commit is hex digits; {hex:?} is not"),
        })
    };
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[high, low]| Ok(digit(high)? << 4 | digit(low)?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commit_round_trips_through_hex() {
        let sha1 = (0u8..20).collect::<Vec<_>>();
        let sha256 = (200u8..232).collect::<Vec<_>>();
        for commit in [sha1, sha256] {
            let hex = commit_hex(&commit);
            assert_eq!(hex.len(), commit.len() * 2);
            assert_eq!(parse_commit_hex(&hex).unwrap(), commit);
            assert_eq!(parse_commit_hex(&hex.to_uppercase()).unwrap(), commit);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn publication_requires_the_original_parent_and_checkout_at_the_workspace_path() {
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join(".wheat")).unwrap();
        fs::create_dir(root.join("vendor")).unwrap();
        let lock = WorkspaceLock::acquire(&root).unwrap();
        let stage =
            sys::make_owned_directory_at(lock.control(), OsStr::new("stage"), 0o700).unwrap();
        let checkout = sys::make_owned_directory_at(&stage, OsStr::new("checkout"), 0o755).unwrap();
        let path = "vendor/module";
        let (parent, name) = open_parent(lock.root(), path).unwrap();
        let expected_parent = parent.metadata().unwrap();
        let expected_checkout = checkout.metadata().unwrap();
        let verify =
            || verify_publication(&root, &lock, path, &expected_parent, &expected_checkout);

        let moved = temp.path().join("moved");
        fs::rename(root.join("vendor"), &moved).unwrap();
        fs::create_dir(root.join("vendor")).unwrap();
        publish(&stage, &checkout, &parent, name, None, &mut false).unwrap();
        assert!(moved.join("module").is_dir());
        assert!(verify().is_err());

        fs::remove_dir(root.join("vendor")).unwrap();
        fs::rename(&moved, root.join("vendor")).unwrap();
        verify().unwrap();
        fs::rename(root.join(path), &moved).unwrap();
        fs::create_dir(root.join(path)).unwrap();
        assert!(verify().is_err());
    }

    #[test]
    fn only_a_whole_commit_id_parses() {
        for hex in ["", "abc", &"a".repeat(41), &"g".repeat(40), &"0".repeat(63)] {
            assert!(parse_commit_hex(hex).is_err(), "{hex:?}");
        }
    }
}
