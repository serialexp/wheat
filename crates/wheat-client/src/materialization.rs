//! Crash-recoverable materialization of a separate-store workspace.
//!
//! The immutable journal records only the old-to-target tree delta. Every changed
//! workspace leaf is authenticated against its exact raw old value before the
//! journal is published. Installation then uses descriptor-relative, no-follow
//! operations: creates use `RENAME_NOREPLACE`, replacements use
//! `RENAME_EXCHANGE`, and deletions exchange through a private tombstone. Recovery
//! derives state from the authenticated workspace and transaction leaves and
//! refuses every ambiguous state.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;
use wheat_core::{
    ContentId, FileKind, FileValue, MATERIALIZATION_PROGRESS_RECORD_ENCODED_SIZE,
    MaterializationProgressFields, TreeId, VerifiedContent, ViewId,
    decode_materialization_progress_record, encode_materialization_progress_fields,
    encode_materialization_progress_record,
};
use wheat_ignore::WORKSPACE_CONTROL_NAMES as RESERVED;
use wheat_store::{
    ContentReader, ContentStore, MerkleTreeStore, PublicationBarrier, PublicationStore,
    RepositoryHead, TreeDiffLimits, TreeFile, TreeWalkLimits,
};

use crate::{
    dot_git::DotGitGate,
    local::LocalRepository,
    sys,
    workspace_files::{
        RawPreimage, WorkspaceFileError, authenticate_preimage_at,
        authenticate_workspace_preimage_in, observe_workspace_file_in, raw_preimage,
        read_workspace_file_in, workspace_file_is_absent_in,
    },
    workspace_metadata::{MaterializedState, WorkspaceMetadata, WorkspaceMetadataPublishError},
    workspace_names,
};

mod namespace;
use namespace::{apply_respellings, authenticate_adoptions, preflight_names, split_leaf};

const VERSION: u32 = 5;
const JOURNAL_NAME: &str = "materialization.json";
const TRANSACTIONS: &str = "materialization-transactions";
const PROGRESS_NAME: &str = "progress.log";
const PROGRESS_RECORD_BYTES: usize = MATERIALIZATION_PROGRESS_RECORD_ENCODED_SIZE;
const PROGRESS_OPCODE_INSTALL_INTENT: u16 = 1;
const PROGRESS_OPCODE_COMPLETE: u16 = 2;
const PROGRESS_OPCODE_ABORTED: u16 = 3;
const MAX_JOURNAL_BYTES: usize = 192 * 1024 * 1024;
/// Materialization writes a file of any length the format stores; `.wheat.json`'s
/// limit is for capture.
pub const MAX_FILE_BYTES: usize = crate::repository_config::FORMAT_MAX_FILE_BYTES;
/// Scratch that staging streams a value's content through.
const STAGING_SCRATCH_BYTES: usize = 64 * 1024;
/// The most installs staged, recorded and synced together. An abort looks for
/// staged but unrecorded leaves only this far past the recorded intents.
const MAX_BATCH_INSTALLS: usize = 256;
/// A batch's leaves are staged together, each through a store reader that holds a
/// blob stored whole or one chunk of a chunked blob ([`ContentReader::held_bound`]).
/// A batch is closed before those readers' bytes would pass this bound; an install
/// larger than it is a batch of its own. Before installs were staged through
/// readers, a batch held its installs' whole old and new values from staging until
/// they were applied: when the bound was twice the file limit, cloning 32 files of
/// 12 MiB held all 384 MiB at once (peak RSS 430–513 MB); with 64 MiB it peaked at
/// 98 MiB (2026-10-15, publish_content).
const MAX_BATCH_RESIDENT_BYTES: u64 = 64 * 1024 * 1024;
/// Threads that write and sync a batch's staged files, so the filesystem can
/// commit several syncs at once. Importing 4,096 small files on NVMe ext4 took
/// 3.7 s with 8, 1.3 s with 32 and 1.3 s with 64 (2026-10-05).
const STAGING_WORKERS: usize = 32;
#[cfg(test)]
static TEST_PEAK_OWNED_CONTENT_BYTES: AtomicUsize = AtomicUsize::new(0);
/// The most store bytes one staging reader held.
#[cfg(test)]
static TEST_PEAK_READER_HELD_BYTES: AtomicUsize = AtomicUsize::new(0);
const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const TEST_CHECKPOINT_ENV: &str = "WHEAT_TEST_MATERIALIZATION_FAIL_AFTER";
const TEST_CHECKPOINT_OCCURRENCE_ENV: &str = "WHEAT_TEST_MATERIALIZATION_FAIL_OCCURRENCE";
const TEST_CHECKPOINT_MODE_ENV: &str = "WHEAT_TEST_MATERIALIZATION_FAIL_MODE";
const TEST_PAUSE_ENV: &str = "WHEAT_TEST_MATERIALIZATION_PAUSE_AT";
const TEST_PAUSE_FILE_ENV: &str = "WHEAT_TEST_MATERIALIZATION_PAUSE_FILE";
const MAX_ORPHAN_TRANSACTIONS: usize = 1_024;
const MAX_SELECTED_FILES: usize = 250_000;
const MAX_SELECTORS: usize = 250_000;
const MAX_PATH_BYTES: usize = 4_096;
const MAX_TOTAL_PATH_BYTES: usize = 64 * 1024 * 1024;
static CHECKPOINT_OCCURRENCE: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Error)]
#[error("{message}")]
struct RestoreInvalidated {
    message: String,
}

fn restore_invalidated(message: impl Into<String>) -> anyhow::Error {
    RestoreInvalidated {
        message: message.into(),
    }
    .into()
}

fn invalidated_install(install: &Install, message: String) -> anyhow::Error {
    if install.restore_consent {
        restore_invalidated(message)
    } else {
        anyhow::anyhow!(message)
    }
}

/// Report whether the workspace leaf at `path` is exactly `value`: the same kind and raw
/// bytes that materializing `value` would write, or an absent path when `value` is `None`.
///
/// Obstructions that materialization would refuse (an intermediate symlink, an unsupported
/// file type, or an oversized leaf) are reported as a mismatch rather than an error.
pub fn workspace_holds(
    root: &Path,
    content: &ContentStore,
    path: &str,
    value: Option<FileValue>,
) -> Result<bool> {
    if let Some(value) = value.filter(|value| value.kind == FileKind::GitSubmodule) {
        return workspace_holds_submodule(root, path, value);
    }
    workspace_holds_in(&open_directory(root)?, content, path, value)
}

fn workspace_holds_in(
    root: &File,
    content: &ContentStore,
    path: &str,
    value: Option<FileValue>,
) -> Result<bool> {
    let Some(value) = value else {
        return path_is_absent_in(root, path);
    };
    let expected = value_preimage(content, value)?;
    match authenticate_workspace_preimage_in(root, Path::new(path), &expected, MAX_FILE_BYTES) {
        Ok(matches) => Ok(matches),
        Err(
            WorkspaceFileError::IntermediateSymlink
            | WorkspaceFileError::AncestorNotDirectory
            | WorkspaceFileError::UnsupportedFileType
            | WorkspaceFileError::TooLarge { .. },
        ) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Whether the workspace holds the submodule `value` at `path`: a directory checked out
/// at its commit, or one with no commit checked out, which status reads as unchanged.
fn workspace_holds_submodule(root: &Path, path: &str, value: FileValue) -> Result<bool> {
    if !path_is_directory(&open_directory(root)?, path)? {
        return Ok(false);
    }
    Ok(match crate::submodules::checkout_commit(root, path)? {
        None => true,
        Some(commit) => VerifiedContent::new(commit.as_slice()).id() == value.content,
    })
}

/// What a plan does to Git submodule directories beside its leaf installs. A submodule
/// is a directory Wheat makes and never writes into: what is checked out there belongs
/// to Git. Recovery derives these from the trees again, as it does the installs, and
/// each step is idempotent, so they are not journaled.
#[derive(Debug, Default, Eq, PartialEq)]
struct SubmoduleDirectories {
    /// The target's submodules whose directories must exist; one that already does,
    /// checked out or not, is left as it is.
    ensure: Vec<String>,
    /// Submodules the target drops: each directory is removed when empty, with its
    /// emptied parents. A populated checkout is left alone, and status then reports
    /// it as a nested repository.
    release: Vec<String>,
}

fn is_submodule(value: Option<FileValue>) -> bool {
    value.is_some_and(|value| value.kind == FileKind::GitSubmodule)
}

/// Checks that a submodule entry holds one Git object id, as the importer stores it.
fn validate_submodule(content: &ContentStore, path: &str, value: FileValue) -> Result<()> {
    let commit = content
        .get_bounded(value.content, 32)
        .with_context(|| format!("submodule entry {path:?} is not a Git commit id"))?;
    wheat_core::validate_git_submodule_oid(&commit)
        .map_err(|reason| anyhow::anyhow!("submodule entry {path:?}: {reason}"))
}

/// The target files a first materialization installs, and its submodule directories.
fn split_submodules(
    content: &ContentStore,
    files: Vec<TreeFile>,
) -> Result<(Vec<TreeFile>, SubmoduleDirectories)> {
    let mut directories = SubmoduleDirectories::default();
    let mut leaves = Vec::with_capacity(files.len());
    for file in files {
        if file.value.kind == FileKind::GitSubmodule {
            validate_submodule(content, &file.path, file.value)?;
            directories.ensure.push(file.path);
        } else {
            leaves.push(file);
        }
    }
    Ok((leaves, directories))
}

fn initial_installs(files: Vec<TreeFile>) -> Vec<Install> {
    files
        .into_iter()
        .enumerate()
        .map(|(index, file)| Install {
            path: file.path,
            old: None,
            new: Some(file.value),
            observed: None,
            restore_consent: false,
            empty_directory: false,
            staged: format!("leaf-{index:08x}"),
            respell: None,
            tombstone: None,
        })
        .collect()
}

/// Refuses, before anything is written, a plan whose submodule directories cannot be
/// made or whose files would land in a populated checkout.
fn preflight_submodule_directories(
    root: &File,
    installs: &[Install],
    directories: &SubmoduleDirectories,
) -> Result<()> {
    let removed = installs
        .iter()
        .filter(|install| install.old.is_some() && install.new.is_none())
        .map(|install| install.path.as_str())
        .collect::<HashSet<_>>();
    for path in &directories.ensure {
        let cleared = removed.contains(path.as_str())
            || path_ancestors(path).any(|ancestor| removed.contains(ancestor));
        match read_workspace_file_in(root, Path::new(path), 0) {
            Ok(None) | Err(WorkspaceFileError::LeafIsDirectory) => {}
            Ok(Some(_))
            | Err(WorkspaceFileError::AncestorNotDirectory | WorkspaceFileError::TooLarge { .. })
                if cleared => {}
            Ok(Some(_)) | Err(WorkspaceFileError::TooLarge { .. }) => bail!(
                "refusing to overwrite untracked workspace path {path:?} with a submodule directory"
            ),
            Err(error) => {
                return Err(error).with_context(|| format!("inspect submodule path {path:?}"));
            }
        }
    }
    let populated = |path: &str| -> Result<bool> {
        Ok(path_is_directory(root, path)? && !directory_is_empty(root, path)?)
    };
    // In a materialization, an empty-directory install is a submodule becoming a file.
    for install in installs.iter().filter(|install| install.empty_directory) {
        ensure!(
            !populated(&install.path)?,
            "refusing to replace populated submodule checkout {:?}",
            install.path
        );
    }
    if !directories.release.is_empty() {
        let mut target_directories = HashSet::new();
        for install in installs.iter().filter(|install| install.new.is_some()) {
            insert_parent_paths(&install.path, &mut target_directories);
        }
        for path in &directories.release {
            ensure!(
                !(target_directories.contains(path.as_str()) && populated(path)?),
                "refusing to write tracked files into populated submodule checkout {path:?}"
            );
        }
    }
    Ok(())
}

/// Releases and makes the plan's submodule directories, after its leaf installs.
fn apply_submodule_directories(root: &File, directories: &SubmoduleDirectories) -> Result<()> {
    for path in &directories.release {
        release_submodule_directory(root, path)
            .with_context(|| format!("remove submodule directory {path:?}"))?;
    }
    for path in &directories.ensure {
        ensure_parent_directories(root, path)
            .and_then(|()| {
                let (parent, name) = open_parent(root, path)?;
                mkdirat_if_missing(&parent, name, 0o755)
            })
            .with_context(|| format!("make submodule directory {path:?}"))?;
    }
    checkpoint("submodule-directories")
}

/// Removes the directory of a dropped submodule when it is empty, then each parent it
/// leaves empty. Anything else there, a checkout above all, stays.
fn release_submodule_directory(root: &File, path: &str) -> Result<()> {
    let mut current = Some(path);
    while let Some(relative) = current {
        if !path_is_directory(root, relative)? {
            return Ok(());
        }
        let (parent, name) = open_parent(root, relative)?;
        match remove_directory_if_exists(&parent, name) {
            Ok(()) => sys::sync_directory(&parent)?,
            Err(error) if is_directory_not_empty(&error) => return Ok(()),
            Err(error) => return Err(error),
        }
        current = relative.rsplit_once('/').map(|(parent, _)| parent);
    }
    Ok(())
}

/// The leaf that materializing `value` leaves, from the store's length metadata.
fn value_preimage(content: &ContentStore, value: FileValue) -> Result<RawPreimage> {
    let length = content.logical_length(value.content)?;
    ensure!(
        length <= MAX_FILE_BYTES as u64,
        "materialized file exceeds byte limit"
    );
    Ok(RawPreimage::of_value(value, length))
}

pub fn path_is_absent(root: &Path, path: &str) -> Result<bool> {
    path_is_absent_in(&open_directory(root)?, path)
}

fn path_is_absent_in(root: &File, path: &str) -> Result<bool> {
    match observe_workspace_file_in(root, Path::new(path), 0) {
        Ok(None) => Ok(true),
        Ok(Some(_))
        | Err(
            WorkspaceFileError::UnsupportedFileType
            | WorkspaceFileError::AncestorNotDirectory
            | WorkspaceFileError::TooLarge { .. }
            | WorkspaceFileError::IntermediateSymlink,
        ) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn is_shadowed_by_exact_obstruction(
    path: &str,
    obstructions: &HashSet<&str>,
    mut inspected_ancestor: impl FnMut(&str),
) -> bool {
    let mut parent = Path::new(path).parent();
    while let Some(relative_path) = parent {
        let Some(relative) = relative_path.to_str().filter(|path| !path.is_empty()) else {
            break;
        };
        inspected_ancestor(relative);
        if obstructions.contains(relative) {
            return true;
        }
        parent = relative_path.parent();
    }
    false
}

fn descendant_representatives<'a>(
    selectors: &'a [String],
    selected: &'a std::collections::BTreeMap<String, FileValue>,
    mut inspected_ancestor: impl FnMut(&str),
) -> HashMap<&'a str, FileValue> {
    let selector_index = selectors.iter().map(String::as_str).collect::<HashSet<_>>();
    let mut representatives = HashMap::with_capacity(selectors.len().min(selected.len()));
    for (path, value) in selected {
        let mut parent = Path::new(path).parent();
        while let Some(relative_path) = parent {
            let Some(relative) = relative_path.to_str().filter(|path| !path.is_empty()) else {
                break;
            };
            inspected_ancestor(relative);
            if selector_index.contains(relative) {
                representatives.entry(relative).or_insert(*value);
            }
            parent = relative_path.parent();
        }
    }
    representatives
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Install {
    path: String,
    old: Option<FileValue>,
    new: Option<FileValue>,
    /// Restore consent authenticates the exact raw value observed before the
    /// immutable journal was published, rather than merely the pinned value.
    observed: Option<RawPreimage>,
    restore_consent: bool,
    /// The exact selected leaf was obstructed by an observed empty directory.
    empty_directory: bool,
    staged: String,
    tombstone: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    respell: Option<Respell>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Respell {
    /// Only a sibling in the destination parent may be respelled.
    from: String,
    mode: RespellMode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RespellMode {
    Exclusive,
    ReplaceAlias,
    AdoptDirectory,
    AdoptLeaf,
}

impl RespellMode {
    fn renames(self) -> bool {
        matches!(self, Self::Exclusive | Self::ReplaceAlias)
    }
}

impl From<RespellMode> for sys::Rename {
    fn from(mode: RespellMode) -> Self {
        match mode {
            RespellMode::Exclusive => Self::NoReplace,
            RespellMode::ReplaceAlias => Self::Replace,
            RespellMode::AdoptDirectory | RespellMode::AdoptLeaf => {
                unreachable!("adoption does not rename")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Materialize,
    Restore,
    Submodule,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    operation: Operation,
    transaction_id: Uuid,
    workspace_id: Uuid,
    store_id: Uuid,
    source: Option<MaterializedState>,
    active_label: Option<String>,
    basis: ViewId,
    observed_label_binding: ViewId,
    selected_frontier: Option<ViewId>,
    /// Canonical selectors authorizing a restore; empty for materialization.
    selectors: Vec<String>,
    target: MaterializedState,
    installs: Vec<Install>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submodule: Option<crate::submodules::PublicationIntent>,
}

/// The authenticated descendants and operation boundary for one directory-to-file
/// transition. Both sets make directory inventory membership checks constant-time.
/// Paths borrow slices of the authenticated installs so deep prefixes are not copied.
struct ReplacedDirectoryPlan<'a> {
    expected_leaves: HashSet<&'a str>,
    expected_directories: HashSet<&'a str>,
    first_descendant_operation: usize,
}

/// Structural facts derived once from an authenticated plan. Keeping these indices
/// outside the per-install path makes flat plans O(K log K), while ancestor work is
/// bounded by path depth rather than by the number of installs. Every indexed path
/// borrows an install path allocation, avoiding quadratic bytes for deep prefixes.
struct PlannerContext<'a> {
    removed_paths: BTreeSet<&'a str>,
    replaced_directories: HashMap<&'a str, ReplacedDirectoryPlan<'a>>,
    source_directories: HashSet<&'a str>,
    target_directories: HashSet<&'a str>,
}

impl<'a> PlannerContext<'a> {
    fn new(installs: &'a [Install]) -> Self {
        Self::new_with_replacement_lookup(installs, |_| {})
    }

    fn new_with_replacement_lookup(
        installs: &'a [Install],
        mut inspected_ancestor: impl FnMut(&str),
    ) -> Self {
        let removed_paths = installs
            .iter()
            .filter(|install| install.old.is_some() && install.new.is_none())
            .map(|install| install.path.as_str())
            .collect::<BTreeSet<_>>();
        let replacement_operations = installs
            .iter()
            .enumerate()
            .filter(|(_, install)| install.old.is_none() && install.new.is_some())
            .map(|(index, install)| (install.path.as_str(), index))
            .collect::<HashMap<_, _>>();
        let mut replaced_directories = HashMap::<&str, ReplacedDirectoryPlan<'_>>::new();
        for (operation, install) in installs
            .iter()
            .enumerate()
            .filter(|(_, install)| install.old.is_some() && install.new.is_none())
        {
            let mut ancestor = Path::new(&install.path).parent();
            while let Some(relative) = ancestor {
                let Some(relative) = relative.to_str().filter(|path| !path.is_empty()) else {
                    break;
                };
                inspected_ancestor(relative);
                if replacement_operations.contains_key(relative) {
                    let plan = replaced_directories.entry(relative).or_insert_with(|| {
                        ReplacedDirectoryPlan {
                            expected_leaves: HashSet::new(),
                            expected_directories: HashSet::new(),
                            first_descendant_operation: operation,
                        }
                    });
                    plan.expected_leaves.insert(install.path.as_str());
                    plan.first_descendant_operation =
                        plan.first_descendant_operation.min(operation);
                    let mut directory = Path::new(&install.path).parent();
                    while let Some(expected_path) = directory {
                        let Some(expected) = expected_path.to_str() else {
                            break;
                        };
                        if expected == relative {
                            break;
                        }
                        plan.expected_directories.insert(expected);
                        directory = expected_path.parent();
                    }
                    break;
                }
                ancestor = Path::new(relative).parent();
            }
        }

        let mut source_directories = HashSet::new();
        let mut target_directories = HashSet::new();
        for install in installs {
            if install.old.is_some() {
                insert_parent_paths(&install.path, &mut source_directories);
            }
            if install.new.is_some() {
                insert_parent_paths(&install.path, &mut target_directories);
            }
        }
        Self {
            removed_paths,
            replaced_directories,
            source_directories,
            target_directories,
        }
    }

    fn is_shadowed_by_removed_leaf(&self, path: &str) -> bool {
        self.shadowing_removed_leaf(path, |_| {})
    }

    fn shadowing_removed_leaf(&self, path: &str, mut inspected: impl FnMut(&Path)) -> bool {
        let mut parent = Path::new(path).parent();
        while let Some(relative) = parent {
            if relative.as_os_str().is_empty() {
                break;
            }
            inspected(relative);
            if relative
                .to_str()
                .is_some_and(|path| self.removed_paths.contains(path))
            {
                return true;
            }
            parent = relative.parent();
        }
        false
    }
}

fn insert_parent_paths<'a>(path: &'a str, directories: &mut HashSet<&'a str>) {
    let mut parent = Path::new(path).parent();
    while let Some(relative) = parent {
        if relative.as_os_str().is_empty() {
            break;
        }
        // Install paths have already been validated as UTF-8 strings, and every
        // parent produced here is a byte-aligned slice of that same string.
        directories.insert(relative.to_str().expect("parent of UTF-8 install path"));
        parent = relative.parent();
    }
}

pub struct WorkspaceLock {
    lock: File,
    control: File,
    root: File,
}

impl WorkspaceLock {
    #[tracing::instrument(name = "workspace_lock", level = "debug", skip_all)]
    pub fn acquire(root: &Path) -> Result<Self> {
        let root = open_directory(root)?;
        let control = open_dir_at(&root, ".wheat")?;
        let file = sys::open_file_at(
            &control,
            "workspace.lock",
            sys::OpenFile {
                read: true,
                write: true,
                append: false,
                creation: sys::Creation::IfMissing,
                mode: 0o600,
            },
        )
        .context("open Wheat workspace lock")?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("workspace is locked by another operation");
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        Ok(Self {
            lock: file,
            control,
            root,
        })
    }

    pub fn read_metadata(&self, root: &Path) -> Result<WorkspaceMetadata> {
        WorkspaceMetadata::read_from_control(self.control(), root)
    }

    pub(crate) fn root(&self) -> &File {
        &self.root
    }

    pub fn control(&self) -> &File {
        &self.control
    }

    pub(crate) fn witness(&self) -> &File {
        &self.lock
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

pub async fn materialize(
    root: &Path,
    repository: &LocalRepository,
    metadata: &mut WorkspaceMetadata,
    head: RepositoryHead,
    active_label: Option<String>,
    basis: ViewId,
    selected_frontier: Option<ViewId>,
    tree: TreeId,
    dot_git: DotGitGate,
) -> Result<()> {
    let lock = WorkspaceLock::acquire(root)?;
    materialize_locked(
        root,
        &lock,
        repository,
        metadata,
        head,
        active_label,
        basis,
        selected_frontier,
        tree,
        dot_git,
    )
    .await
}

pub async fn materialize_locked(
    root: &Path,
    lock: &WorkspaceLock,
    repository: &LocalRepository,
    metadata: &mut WorkspaceMetadata,
    head: RepositoryHead,
    active_label: Option<String>,
    basis: ViewId,
    selected_frontier: Option<ViewId>,
    tree: TreeId,
    dot_git: DotGitGate,
) -> Result<()> {
    let control = lock.control();
    let persisted = lock.read_metadata(root)?;
    ensure!(
        persisted.workspace_id == metadata.workspace_id
            && persisted.store == metadata.store
            && persisted.store.store_id == repository.store_id,
        "workspace/store identity changed while materialization was resolved"
    );
    *metadata = persisted;
    recover_locked(root, lock, repository, metadata).await?;

    let view = selected_frontier.unwrap_or(basis);
    let target = MaterializedState {
        repository_head: head.into(),
        view,
        tree,
    };
    if metadata.materialized.as_ref() == Some(&target)
        && metadata.active_label == active_label
        && metadata.basis == basis
        && metadata.observed_label_binding == basis
        && metadata.selected_frontier == selected_frontier
    {
        ensure!(
            repository.heads.read()? == head,
            "repository head changed while materialization was resolved"
        );
        return Ok(());
    }

    let transaction_id = Uuid::now_v7();
    let source = metadata.materialized.clone();
    let (mut installs, submodules) = if let Some(current) = &source {
        plan_delta(repository, current.tree, tree, transaction_id).await?
    } else {
        let files = target_files(repository, tree).await?;
        let (files, submodules) = split_submodules(&repository.content, files)?;
        validate_materializable(repository, &files)?;
        validate_initial_workspace(lock.root(), &files)?;
        (initial_installs(files), submodules)
    };
    let pairs = preflight_names(
        lock,
        &installs,
        &submodules,
        std::iter::empty(),
        repository,
        source.as_ref().map(|_| tree),
    )
    .await?;
    if !pairs.is_empty() {
        let mut paired_sources = HashSet::with_capacity(pairs.len());
        for (from, to, respell) in pairs {
            installs[to].old = installs[from].old;
            installs[to].respell = Some(respell);
            paired_sources.insert(from);
        }
        let mut index = 0;
        installs.retain(|_| {
            let keep = !paired_sources.contains(&index);
            index += 1;
            keep
        });
    }
    authenticate_adoptions(lock.root(), control, repository, &installs)?;
    preflight_submodule_directories(lock.root(), &installs, &submodules)?;
    let installs = preflight_materialization(lock.root(), repository, installs)?;
    // Before the journal exists, so a refusal leaves the workspace untouched.
    dot_git.check(writes(&installs).chain(submodules.ensure.iter().map(String::as_str)))?;
    let journal = Journal {
        version: VERSION,
        operation: Operation::Materialize,
        transaction_id,
        workspace_id: metadata.workspace_id,
        store_id: metadata.store.store_id,
        source,
        active_label,
        basis,
        observed_label_binding: basis,
        selected_frontier,
        selectors: Vec::new(),
        target,
        installs,
        submodule: None,
    };
    let planner = PlannerContext::new(&journal.installs);
    checkpoint("preflight-complete")?;
    ensure!(
        repository.heads.read()? == head,
        "repository head changed while materialization was planned"
    );
    let journal_bytes = encode_journal(&journal)?;
    crate::workspace_registry_service::transition_materialization(
        root,
        &metadata.store.path,
        metadata,
        head,
        view,
        tree,
    )?;
    let (tx, mut progress) = match create_transaction(control, transaction_id) {
        Ok(transaction) => transaction,
        Err(error) => {
            crate::workspace_registry_service::reconcile(root, &metadata.store.path, metadata)?;
            return Err(error);
        }
    };
    if let Err(error) = write_journal(control, &journal_bytes) {
        if !journal_exists(control)? {
            cleanup_abandoned_transaction(control, transaction_id, &tx)?;
            crate::workspace_registry_service::reconcile(root, &metadata.store.path, metadata)?;
        }
        return Err(error);
    }
    checkpoint("journal-created")?;
    let complete = roll_forward(
        lock.root(),
        control,
        repository,
        &tx,
        &mut progress,
        &journal,
        &planner,
    )?;
    checkpoint("all-installed")?;
    apply_submodule_directories(lock.root(), &submodules)?;
    authenticate_adoptions(lock.root(), control, repository, &journal.installs)?;
    publish_target(control, metadata, &journal)?;
    checkpoint("target-published")?;
    if !complete {
        append_completion(
            &mut progress,
            journal.transaction_id,
            journal.installs.len(),
        )?;
        checkpoint("completion-persisted")?;
    }
    cleanup_committed(control, repository, &journal, &tx)?;
    crate::workspace_registry_service::reconcile(root, &metadata.store.path, metadata)?;
    Ok(())
}

pub async fn restore(
    root: &Path,
    repository: &LocalRepository,
    metadata: &mut WorkspaceMetadata,
    selectors: &[String],
    dot_git: DotGitGate,
) -> Result<usize> {
    let lock = WorkspaceLock::acquire(root)?;
    let control = lock.control();
    let persisted = lock.read_metadata(root)?;
    ensure!(
        persisted.workspace_id == metadata.workspace_id
            && persisted.store == metadata.store
            && persisted.store.store_id == repository.store_id,
        "workspace/store identity changed while restore was resolved"
    );
    *metadata = persisted;
    recover_locked(root, &lock, repository, metadata).await?;
    let pinned = metadata
        .materialized
        .clone()
        .context("workspace has no pinned materialized tree")?;
    ensure!(
        !selectors.is_empty(),
        "at least one restore path is required"
    );

    let mut normalized_selectors = selectors.to_vec();
    normalized_selectors.sort_unstable();
    normalized_selectors.dedup();
    validate_selectors(&normalized_selectors)?;
    let selected = expand_restore_selectors(repository, pinned.tree, &normalized_selectors).await?;
    let (selected, submodules) = split_selected_submodules(&repository.content, selected)?;

    let transaction_id = Uuid::now_v7();
    let mut installs = Vec::with_capacity(selected.len() + normalized_selectors.len());
    preflight_names(
        &lock,
        &[],
        &submodules,
        selected.keys().map(String::as_str),
        repository,
        Some(pinned.tree),
    )
    .await?;
    let representatives = descendant_representatives(&normalized_selectors, &selected, |_| {});
    let mut structural_obstructions = HashSet::new();
    for selector in &normalized_selectors {
        let Some(representative) = representatives.get(selector.as_str()) else {
            continue;
        };
        match observe_workspace_file_in(lock.root(), Path::new(selector), MAX_FILE_BYTES) {
            Ok(Some(observed)) => {
                structural_obstructions.insert(selector.as_str());
                let index = installs.len();
                installs.push(Install {
                    path: selector.clone(),
                    old: Some(*representative),
                    new: None,
                    observed: Some(observed),
                    restore_consent: true,
                    empty_directory: false,
                    staged: format!("leaf-{index:08x}"),
                    respell: None,
                    tombstone: Some(
                        format!("wheat-delete-v1:{transaction_id}:{index:08x}").into_bytes(),
                    ),
                });
            }
            Ok(None)
            | Err(
                WorkspaceFileError::UnsupportedFileType | WorkspaceFileError::AncestorNotDirectory,
            ) => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("observe restore structure {selector:?}"));
            }
        }
    }
    let mut total = 0_u64;
    for (path, value) in selected {
        let shadowed_by_obstruction =
            is_shadowed_by_exact_obstruction(&path, &structural_obstructions, |_| {});
        let (observed, empty_directory) = if shadowed_by_obstruction {
            (None, false)
        } else {
            match observe_workspace_file_in(lock.root(), Path::new(&path), MAX_FILE_BYTES) {
                Ok(observed) => (observed, false),
                Err(crate::workspace_files::WorkspaceFileError::UnsupportedFileType)
                    if path_is_directory(lock.root(), &path)? =>
                {
                    ensure!(
                        directory_is_empty(lock.root(), &path)?,
                        "refusing to replace nonempty workspace directory {path:?}"
                    );
                    (None, true)
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("observe restore path {path:?}"));
                }
            }
        };
        let length = materializable_length(&repository.content, value)
            .with_context(|| format!("restore path {path:?}"))?;
        if observed.as_ref() == Some(&RawPreimage::of_value(value, length)) {
            continue;
        }
        total = total
            .checked_add(length)
            .context("restore byte count overflow")?;
        ensure!(total <= MAX_TOTAL_BYTES, "restore exceeds total byte limit");
        let index = installs.len();
        installs.push(Install {
            path,
            old: observed.as_ref().map(|_| value),
            new: Some(value),
            observed,
            restore_consent: true,
            empty_directory,
            staged: format!("leaf-{index:08x}"),
            respell: None,
            tombstone: None,
        });
    }
    installs.sort_by(|left, right| left.path.cmp(&right.path));
    for (index, install) in installs.iter_mut().enumerate() {
        install.staged = format!("leaf-{index:08x}");
        if install.new.is_none() {
            install.tombstone =
                Some(format!("wheat-delete-v1:{transaction_id}:{index:08x}").into_bytes());
        }
    }
    // Before the journal exists, so a refusal leaves the workspace untouched.
    preflight_submodule_directories(lock.root(), &installs, &submodules)?;
    dot_git.check(writes(&installs).chain(submodules.ensure.iter().map(String::as_str)))?;
    if installs.is_empty() {
        // Making a directory needs no journal: doing it again is harmless.
        apply_submodule_directories(lock.root(), &submodules)?;
        return Ok(0);
    }
    let journal = Journal {
        version: VERSION,
        operation: Operation::Restore,
        transaction_id,
        workspace_id: metadata.workspace_id,
        store_id: metadata.store.store_id,
        source: Some(pinned.clone()),
        active_label: metadata.active_label.clone(),
        basis: metadata.basis,
        observed_label_binding: metadata.observed_label_binding,
        selected_frontier: metadata.selected_frontier,
        selectors: normalized_selectors,
        target: pinned,
        installs,
        submodule: None,
    };
    let planner = PlannerContext::new(&journal.installs);
    authenticate_preflight(lock.root(), repository, &journal.installs, &planner)?;
    checkpoint("preflight-complete")?;
    let journal_bytes = encode_journal(&journal)?;
    let (tx, mut progress) = create_transaction(control, transaction_id)?;
    if let Err(error) = write_journal(control, &journal_bytes) {
        if !journal_exists(control)? {
            cleanup_abandoned_transaction(control, transaction_id, &tx)?;
        }
        return Err(error);
    }
    checkpoint("journal-created")?;
    let complete = match roll_forward(
        lock.root(),
        control,
        repository,
        &tx,
        &mut progress,
        &journal,
        &planner,
    ) {
        Ok(complete) => complete,
        Err(error) if error.downcast_ref::<RestoreInvalidated>().is_some() => {
            abort_restore(control, repository, &tx, &mut progress, &journal)?;
            return Err(error).context(
                "restore plan was invalidated by a changed selected path; preserved the new value",
            );
        }
        Err(error) => return Err(error),
    };
    checkpoint("all-installed")?;
    apply_submodule_directories(lock.root(), &submodules)?;
    if !complete {
        append_completion(
            &mut progress,
            journal.transaction_id,
            journal.installs.len(),
        )?;
        checkpoint("completion-persisted")?;
    }
    cleanup_committed(control, repository, &journal, &tx)?;
    Ok(journal
        .installs
        .iter()
        .filter(|install| install.new.is_some())
        .count())
}

/// The paths `installs` writes a file to. Deletions write nothing.
fn writes(installs: &[Install]) -> impl Iterator<Item = &str> {
    installs
        .iter()
        .filter(|install| install.new.is_some())
        .map(|install| install.path.as_str())
}

fn validate_selectors(selectors: &[String]) -> Result<()> {
    ensure!(!selectors.is_empty(), "restore selectors are empty");
    ensure!(
        selectors.len() <= MAX_SELECTORS,
        "restore exceeds selector count limit"
    );
    let mut total = 0usize;
    let mut previous: Option<&str> = None;
    for selector in selectors {
        validate_path(selector)?;
        total = total
            .checked_add(selector.len())
            .context("restore selector byte count overflow")?;
        ensure!(
            total <= MAX_TOTAL_PATH_BYTES,
            "restore selectors exceed path byte limit"
        );
        ensure!(
            previous.is_none_or(|prior| prior < selector.as_str()),
            "restore selectors are not canonical"
        );
        previous = Some(selector);
    }
    Ok(())
}

/// The selected files a restore writes, and the directories of the selected submodules.
fn split_selected_submodules(
    content: &ContentStore,
    selected: std::collections::BTreeMap<String, FileValue>,
) -> Result<(
    std::collections::BTreeMap<String, FileValue>,
    SubmoduleDirectories,
)> {
    let mut directories = SubmoduleDirectories::default();
    let mut files = std::collections::BTreeMap::new();
    for (path, value) in selected {
        if value.kind == FileKind::GitSubmodule {
            validate_submodule(content, &path, value)?;
            directories.ensure.push(path);
        } else {
            files.insert(path, value);
        }
    }
    Ok((files, directories))
}

async fn expand_restore_selectors(
    repository: &LocalRepository,
    tree: TreeId,
    selectors: &[String],
) -> Result<std::collections::BTreeMap<String, FileValue>> {
    use wheat_store::TreeSelectionLimits;

    let files = MerkleTreeStore::new(&repository.objects)
        .select_paths(
            tree,
            selectors,
            TreeSelectionLimits {
                max_files: MAX_SELECTED_FILES,
                max_path_bytes: MAX_TOTAL_PATH_BYTES,
                max_selectors: MAX_SELECTORS,
                max_selector_path_bytes: MAX_TOTAL_PATH_BYTES,
                ..TreeSelectionLimits::default()
            },
        )
        .await?;
    Ok(files
        .into_iter()
        .map(|file| (file.path, file.value))
        .collect())
}

#[tracing::instrument(name = "recover_materialization", level = "debug", skip_all)]
pub async fn recover_locked(
    root: &Path,
    lock: &WorkspaceLock,
    repository: &LocalRepository,
    metadata: &mut WorkspaceMetadata,
) -> Result<()> {
    let control = lock.control();
    workspace_names::cleanup_probe(control)?;
    let Some((journal, journal_file)) = read_journal(control)? else {
        cleanup_orphan_transactions(control)?;
        crate::workspace_registry_service::reconcile(root, &metadata.store.path, metadata)?;
        return Ok(());
    };
    if let Some(intent) = &journal.submodule {
        ensure!(
            journal.version == VERSION
                && journal.workspace_id == metadata.workspace_id
                && journal.store_id == metadata.store.store_id
                && journal.store_id == repository.store_id
                && metadata.materialized.as_ref() == Some(&journal.target),
            "submodule journal does not belong to this workspace/store state"
        );
        return crate::submodules::recover_publication(
            root,
            lock,
            repository,
            journal.target.tree,
            journal.transaction_id,
            intent,
            journal_file,
        )
        .await;
    }
    let submodules = authenticate_journal(repository, metadata, &journal).await?;
    let (tx, mut progress) = open_transaction(control, journal.transaction_id)?;
    let barrier =
        PublicationBarrier::new("client.materialization-journal.observed", &journal_file)?;
    // Transaction setup synced the transaction link and progress entry before
    // the journal rename. Re-establish the control-directory and device barrier
    // before recovery can adopt the journal and mutate live workspace state.
    barrier.check_directory(&tx)?;
    barrier.sync_directory(control)?;
    barrier.finish()?.acknowledge();
    let progress_state = read_progress(
        &mut progress,
        journal.transaction_id,
        journal.installs.len(),
    )?;
    if progress_state.complete {
        return cleanup_committed(control, repository, &journal, &tx);
    }
    if progress_state.aborted {
        return cleanup_aborted(control, repository, &journal, &tx, progress_state.intents);
    }
    if journal.operation == Operation::Materialize
        && metadata.materialized.as_ref() == Some(&journal.target)
    {
        ensure!(
            progress_state.intents == journal.installs.len(),
            "published materialization is missing install intents"
        );
        metadata.settle_observed(control, root)?;
        append_completion(
            &mut progress,
            journal.transaction_id,
            journal.installs.len(),
        )?;
        checkpoint("completion-persisted")?;
        return cleanup_committed(control, repository, &journal, &tx);
    }
    ensure!(
        metadata.materialized == journal.source,
        "materialization journal conflicts with workspace metadata"
    );
    let planner = PlannerContext::new(&journal.installs);
    let complete = match roll_forward(
        lock.root(),
        control,
        repository,
        &tx,
        &mut progress,
        &journal,
        &planner,
    ) {
        Ok(complete) => complete,
        Err(error)
            if journal.operation == Operation::Restore
                && error.downcast_ref::<RestoreInvalidated>().is_some() =>
        {
            abort_restore(control, repository, &tx, &mut progress, &journal)?;
            return Err(error).context(
                "restore plan was invalidated by a changed selected path; preserved the new value",
            );
        }
        Err(error) => return Err(error),
    };
    apply_submodule_directories(lock.root(), &submodules)?;
    if journal.operation == Operation::Materialize {
        authenticate_adoptions(lock.root(), control, repository, &journal.installs)?;
        publish_target(control, metadata, &journal)?;
        checkpoint("target-published")?;
    }
    if !complete {
        append_completion(
            &mut progress,
            journal.transaction_id,
            journal.installs.len(),
        )?;
        checkpoint("completion-persisted")?;
    }
    cleanup_committed(control, repository, &journal, &tx)?;
    crate::workspace_registry_service::reconcile(root, &metadata.store.path, metadata)
}

fn publish_target(
    control: &File,
    metadata: &mut WorkspaceMetadata,
    journal: &Journal,
) -> Result<()> {
    let mut next = metadata.clone();
    next.active_label.clone_from(&journal.active_label);
    next.basis = journal.basis;
    next.observed_label_binding = journal.observed_label_binding;
    next.selected_frontier = journal.selected_frontier;
    next.materialized = Some(journal.target.clone());
    let prepared = next.replace_prepared_in(control)?;
    match prepared.publish() {
        Ok(()) => {
            *metadata = next;
            Ok(())
        }
        Err(WorkspaceMetadataPublishError::BeforePublish(error)) => {
            Err(error).context("publish workspace metadata")
        }
        Err(WorkspaceMetadataPublishError::PublishedButUnsynced(error)) => {
            *metadata = next;
            Err(error).context("workspace metadata published but durability barrier failed")
        }
    }
}

async fn target_files(repository: &LocalRepository, tree: TreeId) -> Result<Vec<TreeFile>> {
    let files = MerkleTreeStore::new(&repository.objects)
        .walk_files(tree, TreeWalkLimits::default())
        .await?;
    let mut path_bytes = 0usize;
    for file in &files {
        validate_path(&file.path)?;
        path_bytes = path_bytes
            .checked_add(file.path.len())
            .context("tree path byte count overflow")?;
        ensure!(
            path_bytes <= MAX_TOTAL_PATH_BYTES,
            "tree exceeds aggregate path byte limit"
        );
    }
    Ok(files)
}

/// The leaf installs that take the workspace from tree `old` to `new`, and what
/// happens to submodule directories. A submodule is never an install: one the target
/// keeps or adds needs its directory, and one it drops releases it. A submodule that
/// becomes a file is an empty-directory install, which refuses a populated checkout;
/// a file that becomes a submodule is deleted before its directory is made.
async fn plan_delta(
    repository: &LocalRepository,
    old: TreeId,
    new: TreeId,
    transaction_id: Uuid,
) -> Result<(Vec<Install>, SubmoduleDirectories)> {
    let store = MerkleTreeStore::new(&repository.objects);
    let mut cursor = store.diff_cursor(old, new, TreeDiffLimits::default());
    let mut installs = Vec::new();
    let mut directories = SubmoduleDirectories::default();
    let mut total = 0_u64;
    while let Some(change) = cursor.next().await? {
        validate_path(&change.path)?;
        let was_submodule = is_submodule(change.old);
        if let Some(value) = change
            .new
            .filter(|value| value.kind == FileKind::GitSubmodule)
        {
            validate_submodule(&repository.content, &change.path, value)?;
            directories.ensure.push(change.path.clone());
        } else if was_submodule && change.new.is_none() {
            directories.release.push(change.path.clone());
        }
        let old = change.old.filter(|value| value.kind.is_materialized_file());
        let new = change.new.filter(|value| value.kind.is_materialized_file());
        if old.is_none() && new.is_none() {
            continue;
        }
        if let Some(value) = new {
            total = total
                .checked_add(materializable_length(&repository.content, value)?)
                .context("materialization byte count overflow")?;
            ensure!(
                total <= MAX_TOTAL_BYTES,
                "materialization exceeds total byte limit"
            );
        }
        installs.push(Install {
            path: change.path,
            old,
            new,
            observed: None,
            restore_consent: false,
            empty_directory: was_submodule,
            // Both are named once the installs are in order, below.
            staged: String::new(),
            respell: None,
            tombstone: None,
        });
    }
    // Apply removals before additions so a tracked leaf may become a directory,
    // and remove deeper leaves first so an emptied tracked directory may become a leaf.
    installs.sort_by(|left, right| {
        let class = |install: &Install| match (install.old, install.new) {
            (Some(_), None) => 0_u8,
            (Some(_), Some(_)) => 1,
            (None, Some(_)) => 2,
            _ => 3,
        };
        class(left)
            .cmp(&class(right))
            .then_with(|| {
                let left_depth = left.path.matches('/').count();
                let right_depth = right.path.matches('/').count();
                if class(left) == 0 {
                    right_depth.cmp(&left_depth)
                } else {
                    left_depth.cmp(&right_depth)
                }
            })
            .then_with(|| left.path.cmp(&right.path))
    });
    for (index, install) in installs.iter_mut().enumerate() {
        install.staged = format!("leaf-{index:08x}");
        install.tombstone = install
            .new
            .is_none()
            .then(|| format!("wheat-delete-v1:{transaction_id}:{index:08x}").into_bytes());
    }
    Ok((installs, directories))
}

/// Authenticates the journal against the trees it names, and returns the submodule
/// directories its plan makes and releases, derived from them again.
async fn authenticate_journal(
    repository: &LocalRepository,
    metadata: &WorkspaceMetadata,
    journal: &Journal,
) -> Result<SubmoduleDirectories> {
    ensure!(
        journal.version == VERSION
            && journal.workspace_id == metadata.workspace_id
            && journal.store_id == metadata.store.store_id
            && journal.store_id == repository.store_id
            && (metadata.materialized == journal.source
                || metadata.materialized.as_ref() == Some(&journal.target)),
        "materialization journal does not belong to this workspace/store state"
    );
    let (expected, submodules) = match journal.operation {
        Operation::Materialize => {
            ensure!(
                journal.selectors.is_empty(),
                "materialization journal contains restore selectors"
            );
            authenticate_target(repository, journal).await?;
            match &journal.source {
                Some(source) => {
                    plan_delta(
                        repository,
                        source.tree,
                        journal.target.tree,
                        journal.transaction_id,
                    )
                    .await?
                }
                None => {
                    let files = target_files(repository, journal.target.tree).await?;
                    let (files, submodules) = split_submodules(&repository.content, files)?;
                    (initial_installs(files), submodules)
                }
            }
        }
        Operation::Restore => {
            ensure!(
                journal.source.as_ref() == Some(&journal.target)
                    && journal.active_label == metadata.active_label
                    && journal.basis == metadata.basis
                    && journal.observed_label_binding == metadata.observed_label_binding
                    && journal.selected_frontier == metadata.selected_frontier,
                "restore journal changes the pinned materialized state"
            );
            validate_selectors(&journal.selectors)?;
            let selected =
                expand_restore_selectors(repository, journal.target.tree, &journal.selectors)
                    .await?;
            let (selected, submodules) = split_selected_submodules(&repository.content, selected)?;
            ensure!(
                journal.installs.iter().all(|install| match install.new {
                    Some(value) => selected.get(&install.path).copied() == Some(value),
                    None => journal.selectors.iter().any(|selector| {
                        selector == &install.path
                            && selected.keys().any(|path| {
                                path.strip_prefix(selector)
                                    .is_some_and(|suffix| suffix.starts_with('/'))
                            })
                    }),
                }),
                "restore journal install is outside its canonical selectors"
            );
            ensure!(
                journal
                    .installs
                    .windows(2)
                    .all(|pair| pair[0].path < pair[1].path),
                "restore journal installs are not canonical"
            );
            let installs = journal
                .installs
                .iter()
                .enumerate()
                .map(|(index, install)| {
                    let valid_leaf = install.new.is_some()
                        && install.old.is_none_or(|old| Some(old) == install.new)
                        && (install.empty_directory
                            || install.old.is_some() == install.observed.is_some())
                        && !(install.empty_directory && install.observed.is_some())
                        && install.tombstone.is_none();
                    let valid_structure = install.new.is_none()
                        && install.old.is_some()
                        && install.observed.is_some()
                        && !install.empty_directory
                        && install.tombstone.is_some();
                    ensure!(
                        install.restore_consent
                            && (valid_leaf || valid_structure)
                            && install.staged == format!("leaf-{index:08x}"),
                        "invalid restore journal install"
                    );
                    Ok(install.clone())
                })
                .collect::<Result<Vec<_>>>()?;
            (installs, submodules)
        }
        Operation::Submodule => bail!("unexpected submodule journal in leaf recovery"),
    };
    authenticate_install_list(journal.operation, &journal.installs, expected)?;
    Ok(submodules)
}

/// Rebuild the logical operations from the pinned trees. A journal may pair
/// two canonical siblings but cannot supply a new path, value, or staging name.
fn authenticate_install_list(
    operation: Operation,
    installs: &[Install],
    mut expected: Vec<Install>,
) -> Result<()> {
    if installs.iter().any(|install| install.respell.is_some()) {
        ensure!(
            operation == Operation::Materialize,
            "unexpected restore respelling"
        );
        let mut indices = HashMap::with_capacity(expected.len());
        for (index, install) in expected.iter().enumerate() {
            indices.insert(install.path.as_str(), index);
        }
        let mut removed = HashSet::new();
        let mut pairs = Vec::new();
        let mut source_path = String::new();
        for actual in installs {
            let Some(respell) = &actual.respell else {
                continue;
            };
            let (parent, _) = split_leaf(&actual.path);
            source_path.clear();
            if respell.mode != RespellMode::AdoptDirectory && !parent.is_empty() {
                source_path.push_str(parent);
                source_path.push('/');
            }
            source_path.push_str(&respell.from);
            let from = *indices
                .get(source_path.as_str())
                .context("respelling source is not in the tree delta")?;
            let to = *indices
                .get(actual.path.as_str())
                .context("respelling destination is not in the tree delta")?;
            let source = &expected[from];
            let target = &expected[to];
            ensure!(
                source.new.is_none()
                    && source.old.is_some()
                    && !source.empty_directory
                    && target.old.is_none()
                    && target.new == source.old
                    && !target.empty_directory
                    && removed.insert(from),
                "respelling does not match a single unchanged leaf in the tree delta"
            );
            pairs.push((to, source.old, respell.clone()));
        }
        for (to, old, respell) in pairs {
            expected[to].old = old;
            expected[to].respell = Some(respell);
        }
        let mut index = 0;
        expected.retain(|_| {
            let keep = !removed.contains(&index);
            index += 1;
            keep
        });
    }
    ensure!(
        installs == expected,
        "journal does not match authenticated tree delta"
    );
    Ok(())
}

async fn authenticate_target(repository: &LocalRepository, journal: &Journal) -> Result<()> {
    let head: RepositoryHead = journal.target.repository_head.into();
    let reader = wheat_store::RepositoryReader::new(&repository.objects, &repository.content);
    let envelope = reader.envelope(head.envelope).await?;
    let state = reader.state(envelope.state).await?;
    // The label itself is not read: capture settlement advances the pinned head, whose
    // label may already name another view (or none), while the workspace keeps the
    // binding it observed until it re-reads the label.
    ensure!(
        journal.basis == journal.observed_label_binding,
        "journal label binding does not match its pinned basis"
    );
    reader.retained_view(&state, journal.basis).await?;
    let selected = journal.selected_frontier.unwrap_or(journal.basis);
    ensure!(
        selected == journal.target.view,
        "journal pinned frontier does not match its target view"
    );
    ensure!(
        reader.retained_view(&state, selected).await?.tree == journal.target.tree,
        "journal target view does not resolve to target tree"
    );
    Ok(())
}

pub fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && path.len() <= MAX_PATH_BYTES
            && !path.starts_with('/')
            && !path.as_bytes().contains(&0),
        "invalid materialized path"
    );
    let mut components = path.split('/');
    let first = components.next().expect("nonempty");
    ensure!(
        !RESERVED.iter().any(|name| name.eq_ignore_ascii_case(first)),
        "tree contains reserved path {first:?}"
    );
    ensure!(
        first != "."
            && first != ".."
            && !first.is_empty()
            && first.len() <= 255
            && components.all(|part| {
                !part.is_empty() && part != "." && part != ".." && part.len() <= 255
            }),
        "invalid materialized path"
    );
    Ok(())
}

fn validate_materializable(repository: &LocalRepository, files: &[TreeFile]) -> Result<()> {
    let mut total = 0_u64;
    for file in files {
        total = total
            .checked_add(materializable_length(&repository.content, file.value)?)
            .context("materialization byte count overflow")?;
        ensure!(
            total <= MAX_TOTAL_BYTES,
            "materialization exceeds total byte limit"
        );
    }
    Ok(())
}

/// Checks that `value` can be materialized and returns its byte length, from stored
/// length metadata so planning does not load every file. Only a symlink target, at most
/// 4,095 bytes, is read, to reject NUL bytes. Installation streams each file and
/// authenticates what it wrote against the value's content ID.
fn materializable_length(content: &ContentStore, value: FileValue) -> Result<u64> {
    let length = content.logical_length(value.content)?;
    ensure!(
        length <= MAX_FILE_BYTES as u64,
        "materialized file exceeds byte limit"
    );
    if value.kind == FileKind::Symlink {
        ensure!(
            (1..=4_095).contains(&length),
            "materialized symlink target is not representable"
        );
        let target = content.get_bounded(value.content, 4_095)?;
        ensure!(
            !target.contains(&0),
            "materialized symlink target is not representable"
        );
    }
    Ok(length)
}

fn validate_initial_workspace(root: &File, files: &[TreeFile]) -> Result<()> {
    for file in files {
        match read_workspace_file_in(root, Path::new(&file.path), 0) {
            Ok(None) => {}
            Ok(Some(_)) => bail!(
                "refusing to overwrite untracked workspace path {:?}",
                file.path
            ),
            Err(error) => {
                return Err(error).with_context(|| format!("inspect target path {:?}", file.path));
            }
        }
    }
    Ok(())
}

/// Whether the workspace still holds the install's old value: `old`, the preimage of
/// `install.old`, or nothing when it has none. A restore checks the exact value it
/// observed instead.
fn authenticate_install_preimage(
    root: &File,
    install: &Install,
    old: Option<&RawPreimage>,
) -> Result<bool> {
    if install.restore_consent {
        return match &install.observed {
            Some(observed) => match authenticate_workspace_preimage_in(
                root,
                Path::new(&install.path),
                observed,
                MAX_FILE_BYTES,
            ) {
                Ok(matches) => Ok(matches),
                Err(
                    WorkspaceFileError::IntermediateSymlink
                    | WorkspaceFileError::AncestorNotDirectory
                    | WorkspaceFileError::UnsupportedFileType
                    | WorkspaceFileError::TooLarge { .. },
                ) => Ok(false),
                Err(error) => Err(error.into()),
            },
            None => path_is_absent_in(root, &install.path),
        };
    }
    let path = Path::new(&install.path);
    Ok(match old {
        Some(old) => authenticate_workspace_preimage_in(root, path, old, MAX_FILE_BYTES)?,
        None => workspace_file_is_absent_in(root, path)?,
    })
}

/// Authenticate a materialization plan and drop the leaf operations the workspace
/// already satisfies.
///
/// A leaf that no longer holds its pinned value but already holds the exact target
/// value, or is already absent when the target deletes it, needs no installation.
/// Dropping it lets `materialize` proceed over paths that were written by other
/// means, such as captured workspace bytes, without overwriting anything. Every
/// other mismatch is refused exactly as before.
fn preflight_materialization(
    root: &File,
    repository: &LocalRepository,
    installs: Vec<Install>,
) -> Result<Vec<Install>> {
    let satisfied = authenticate_preflight_with(
        root,
        repository,
        &installs,
        &PlannerContext::new(&installs),
        SatisfiedLeaves::Accept,
    )?;
    if satisfied.is_empty() {
        return Ok(installs);
    }
    let remaining = installs
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !satisfied.contains(index))
        .map(|(_, install)| install)
        .collect::<Vec<_>>();
    // Dropping operations can change the directory-replacement plan, so authenticate
    // the remaining plan exactly as it will be journaled.
    authenticate_preflight(
        root,
        repository,
        &remaining,
        &PlannerContext::new(&remaining),
    )?;
    Ok(remaining)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SatisfiedLeaves {
    Refuse,
    Accept,
}

fn authenticate_preflight(
    root: &File,
    repository: &LocalRepository,
    installs: &[Install],
    planner: &PlannerContext,
) -> Result<()> {
    let satisfied =
        authenticate_preflight_with(root, repository, installs, planner, SatisfiedLeaves::Refuse)?;
    debug_assert!(satisfied.is_empty());
    Ok(())
}

/// Returns the indexes of plain leaf operations whose target the workspace already
/// holds. The set is always empty under [`SatisfiedLeaves::Refuse`].
fn authenticate_preflight_with(
    root: &File,
    repository: &LocalRepository,
    installs: &[Install],
    planner: &PlannerContext,
    satisfied_leaves: SatisfiedLeaves,
) -> Result<BTreeSet<usize>> {
    let mut satisfied = BTreeSet::new();
    for (index, install) in installs.iter().enumerate() {
        if install.respell.is_some() || planner.is_shadowed_by_removed_leaf(&install.path) {
            continue;
        }
        if let Some(replacement) = planner.replaced_directories.get(install.path.as_str()) {
            if !path_is_directory(root, &install.path)? {
                // The planned replacement is already absent or a leaf.
            } else {
                authenticate_replaced_directory(
                    root,
                    &install.path,
                    replacement,
                    install.restore_consent,
                )?;
                continue;
            }
        }
        if install.empty_directory {
            let is_directory = path_is_directory(root, &install.path)?;
            let is_absent = !is_directory && path_is_absent_in(root, &install.path)?;
            if !is_absent && !(is_directory && directory_is_empty(root, &install.path)?) {
                return Err(restore_invalidated(format!(
                    "workspace directory {:?} changed from its exact observed structure",
                    install.path
                )));
            }
            continue;
        }
        let old = install
            .old
            .map(|value| value_preimage(&repository.content, value))
            .transpose()?;
        let matches = authenticate_install_preimage(root, install, old.as_ref())
            .with_context(|| format!("preflight workspace path {:?}", install.path))?;
        if !matches && install.restore_consent {
            return Err(restore_invalidated(format!(
                "workspace path {:?} changed from its exact observed value",
                install.path
            )));
        }
        if !matches
            && satisfied_leaves == SatisfiedLeaves::Accept
            && workspace_holds_in(root, &repository.content, &install.path, install.new)
                .with_context(|| format!("preflight workspace path {:?}", install.path))?
        {
            satisfied.insert(index);
            continue;
        }
        ensure!(
            matches,
            "workspace path {:?} changed from its exact observed value",
            install.path
        );
    }
    Ok(satisfied)
}

fn roll_forward(
    root: &File,
    control: &File,
    repository: &LocalRepository,
    tx: &File,
    progress: &mut File,
    journal: &Journal,
    planner: &PlannerContext,
) -> Result<bool> {
    let state = read_progress(progress, journal.transaction_id, journal.installs.len())?;
    if state.complete {
        return Ok(true);
    }
    let completed = state.intents;
    authenticate_adoptions(root, control, repository, &journal.installs)?;
    if completed == 0 {
        // Re-authenticate the entire plan immediately before its first mutation.
        // This preserves all-or-nothing refusal when recovery starts after a user
        // edit, while the per-operation check below closes the remaining race.
        authenticate_preflight(root, repository, &journal.installs, planner)?;
    }
    // Directory-to-file transitions remove descendants before installing the leaf.
    // Re-inventory each such directory immediately before the first operation so a
    // concurrent untracked sibling is rejected before any tracked descendant moves.
    checkpoint("before-structural-recheck")?;
    for (directory, replacement) in &planner.replaced_directories {
        if completed <= replacement.first_descendant_operation {
            let restore_consent = journal.operation == Operation::Restore;
            authenticate_replaced_directory(root, directory, replacement, restore_consent)?;
        }
    }
    checkpoint("structural-recheck-complete")?;
    if completed == 0 {
        apply_respellings(root, control, repository, progress, &journal.installs)?;
    }
    // A batch's intents are recorded together, and its renames become durable only
    // once the whole batch is applied, so any install of the last recorded batch
    // may have been interrupted. Settle each of them again, one at a time.
    let mut syncs = BatchSyncs::default();
    if state.batch_start < completed {
        let settled = (state.batch_start..completed).try_for_each(|index| {
            let loaded = load_install(repository, index, &journal.installs[index])?;
            #[cfg(test)]
            TEST_PEAK_OWNED_CONTENT_BYTES
                .fetch_max(loaded.resident_bytes as usize, Ordering::Relaxed);
            apply_loaded(root, tx, &loaded, planner, &mut syncs)?;
            checkpoint("installed")
        });
        syncs.flush(tx)?;
        sys::finish_directory_barrier(progress)?;
        settled?;
        checkpoint("batch-synced")?;
    }
    let mut batches = Batcher {
        repository,
        installs: &journal.installs,
        next: completed,
        carried: None,
    };
    loop {
        let mut batch = batches.next_batch()?;
        if batch.is_empty() {
            return Ok(false);
        }
        let (prepared, failure) = stage_batch(root, tx, &repository.content, &batch, planner)?;
        batch.truncate(prepared);
        let Some(last) = batch.last() else {
            return match failure {
                Some(error) => Err(error),
                None => Ok(false),
            };
        };
        let end = last.index + 1;
        checkpoint("staged")?;
        append_install_intents(progress, journal.transaction_id, end)?;
        checkpoint("intent-persisted")?;
        let applied = batch
            .iter()
            .try_for_each(|loaded| apply_batched(root, tx, loaded, planner, &mut syncs));
        // Renames already made stay durable even when a later install fails.
        syncs.flush(tx)?;
        sys::finish_directory_barrier(progress)?;
        applied?;
        checkpoint("batch-synced")?;
        if let Some(error) = failure {
            return Err(error);
        }
    }
}

fn apply_batched<'a>(
    root: &File,
    tx: &File,
    loaded: &LoadedInstall<'a>,
    planner: &PlannerContext,
    syncs: &mut BatchSyncs<'a>,
) -> Result<()> {
    let install = loaded.install;
    if install.empty_directory {
        let (parent, name) = open_parent(root, &install.path)?;
        checkpoint("before-empty-directory-removal")?;
        match remove_directory_if_exists(&parent, name) {
            Ok(()) => {}
            Err(error) if is_directory_not_empty(&error) => {
                return Err(invalidated_install(
                    install,
                    format!(
                        "refusing to replace nonempty workspace directory {:?}",
                        install.path
                    ),
                ));
            }
            Err(error) => return Err(error),
        }
        sys::sync_directory(&parent)?;
        checkpoint("empty-directory-removed")?;
    }
    apply_loaded(root, tx, loaded, planner, syncs)?;
    checkpoint("installed")
}

/// An install with the preimages of its old and new values, from the store's
/// length metadata; no content is read.
struct LoadedInstall<'a> {
    index: usize,
    install: &'a Install,
    old: Option<RawPreimage>,
    new: Option<RawPreimage>,
    /// The store bytes staging the new value holds at once.
    resident_bytes: u64,
}

fn load_install<'a>(
    repository: &LocalRepository,
    index: usize,
    install: &'a Install,
) -> Result<LoadedInstall<'a>> {
    let preimage = |value: Option<FileValue>| {
        value
            .map(|value| value_preimage(&repository.content, value))
            .transpose()
    };
    let old = preimage(install.old)?;
    let new = preimage(install.new)?;
    let resident_bytes = if install.respell.is_some() {
        0
    } else {
        new.as_ref()
            .map_or(0, |new| ContentReader::held_bound(new.length))
    };
    Ok(LoadedInstall {
        index,
        install,
        old,
        new,
        resident_bytes,
    })
}

/// Groups the unrecorded installs into batches. Installs in one batch must not
/// depend on each other being applied first: no install's path is an ancestor of
/// another's (a deleted file whose path becomes a directory, or a directory emptied
/// to become a file). An empty-directory restore is alone in its batch, since its
/// directory is removed after its intent.
struct Batcher<'a> {
    repository: &'a LocalRepository,
    installs: &'a [Install],
    next: usize,
    /// An install loaded for a batch its staging did not fit, which starts the
    /// next batch.
    carried: Option<LoadedInstall<'a>>,
}

impl<'a> Batcher<'a> {
    /// The next batch, empty once every install is batched.
    fn next_batch(&mut self) -> Result<Vec<LoadedInstall<'a>>> {
        let mut batch = Vec::<LoadedInstall<'a>>::new();
        let mut paths = HashSet::<&str>::new();
        let mut ancestors = HashSet::<&str>::new();
        let mut resident = 0_u64;
        while batch.len() < MAX_BATCH_INSTALLS {
            let index = self.next + batch.len();
            let Some(install) = self.installs.get(index) else {
                break;
            };
            if let Some(first) = batch.first()
                && (install.empty_directory
                    || first.install.empty_directory
                    || ancestors.contains(install.path.as_str())
                    || path_ancestors(&install.path).any(|ancestor| paths.contains(ancestor)))
            {
                break;
            }
            let loaded = match self.carried.take() {
                Some(loaded) => loaded,
                None => load_install(self.repository, index, install)?,
            };
            debug_assert_eq!(loaded.index, index);
            if !batch.is_empty() && resident + loaded.resident_bytes > MAX_BATCH_RESIDENT_BYTES {
                self.carried = Some(loaded);
                break;
            }
            resident += loaded.resident_bytes;
            paths.insert(install.path.as_str());
            ancestors.extend(path_ancestors(&install.path));
            batch.push(loaded);
        }
        #[cfg(test)]
        TEST_PEAK_OWNED_CONTENT_BYTES.fetch_max(resident as usize, Ordering::Relaxed);
        self.next += batch.len();
        Ok(batch)
    }
}

/// The proper ancestors of a relative path, nearest first.
fn path_ancestors(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(path.rsplit_once('/').map(|(parent, _)| parent), |path| {
        path.rsplit_once('/').map(|(parent, _)| parent)
    })
}

/// Workspace directories whose renames a batch has not yet made durable. Keep
/// the actual handles, but bound their number independently of the install count:
/// a wide batch can otherwise exhaust macOS's default 256-descriptor limit.
#[derive(Default)]
struct BatchSyncs<'a> {
    directories: HashMap<&'a str, File>,
}

impl<'a> BatchSyncs<'a> {
    /// Remembers `parent`, the open parent directory of `path`.
    fn defer(&mut self, path: &'a str, parent: File) -> Result<()> {
        const MAX_PENDING_DIRECTORIES: usize = 64;
        let key = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        if self.directories.contains_key(key) {
            return Ok(());
        }
        if self.directories.len() == MAX_PENDING_DIRECTORIES {
            self.flush_parents()?;
        }
        self.directories.insert(key, parent);
        Ok(())
    }

    fn flush_parents(&mut self) -> Result<()> {
        for (_, directory) in self.directories.drain() {
            sys::sync_directory(&directory)?;
        }
        Ok(())
    }

    #[tracing::instrument(name = "materialization_batch_sync", level = "debug", skip_all)]
    fn flush(&mut self, tx: &File) -> Result<()> {
        self.flush_parents()?;
        sys::sync_directory(tx)?;
        Ok(())
    }
}

fn apply_loaded<'a>(
    root: &File,
    tx: &File,
    loaded: &LoadedInstall<'a>,
    planner: &PlannerContext,
    syncs: &mut BatchSyncs<'a>,
) -> Result<()> {
    apply_or_recover_install(
        root,
        tx,
        loaded.install,
        loaded.old.as_ref(),
        loaded.new.as_ref(),
        planner,
        syncs,
    )
}

/// A leaf to write into the transaction directory.
struct StagedLeaf<'a> {
    name: &'a str,
    kind: FileKind,
    source: LeafSource<'a>,
}

/// What a staged leaf is written from.
enum LeafSource<'a> {
    /// A deletion's tombstone marker.
    Marker(&'a [u8]),
    /// A value's content, streamed from the store.
    Content(ContentId),
}

/// Checks and prepares a batch's installs in order, writes the staged leaves that
/// are missing, and makes them durable with one sync of the transaction directory.
///
/// An install that fails its check ends the batch there: the installs before it
/// are still staged, and the failure is returned with their count so they can be
/// recorded and applied first, as when installs went one at a time.
#[tracing::instrument(name = "materialization_stage_batch", level = "debug", skip_all)]
fn stage_batch(
    root: &File,
    tx: &File,
    content: &ContentStore,
    batch: &[LoadedInstall<'_>],
    planner: &PlannerContext,
) -> Result<(usize, Option<anyhow::Error>)> {
    let mut leaves = Vec::new();
    let mut prepared = 0;
    let mut failure = None;
    let prepare = tracing::debug_span!("materialization_prepare").entered();
    for loaded in batch {
        match prepare_install(root, tx, loaded, planner) {
            Ok(leaf) => leaves.extend(leaf),
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
        prepared += 1;
    }
    drop(prepare);
    if !leaves.is_empty() {
        write_staged_leaves(tx, content, &leaves)?;
        sys::sync_directory(tx)?;
    }
    Ok((prepared, failure))
}

/// Where a staged leaf is written before it is synced and renamed to its staged
/// name. A staged name therefore only ever holds a complete, synced leaf, and a
/// crash while staging leaves writing debris that never held workspace data.
fn writing_name(staged: &str) -> String {
    format!("writing-{staged}")
}

/// Writes `leaves` under their writing names on up to `STAGING_WORKERS` threads,
/// makes them durable, then renames each to its staged name. Linux flushes the
/// whole batch with one `syncfs`; other platforms sync regular leaves in the
/// workers and sync the transaction directory for symlinks and writing names.
#[tracing::instrument(name = "materialization_write_leaves", level = "debug", skip_all)]
fn write_staged_leaves(tx: &File, content: &ContentStore, leaves: &[StagedLeaf<'_>]) -> Result<()> {
    let next = AtomicUsize::new(0);
    let write = || -> Result<()> {
        while let Some(leaf) = leaves.get(next.fetch_add(1, Ordering::Relaxed)) {
            create_leaf_at(tx, &writing_name(leaf.name), leaf, content)?;
        }
        Ok(())
    };
    let helpers = STAGING_WORKERS.min(leaves.len()).saturating_sub(1);
    std::thread::scope(|scope| {
        let handles = (0..helpers).map(|_| scope.spawn(write)).collect::<Vec<_>>();
        let mut result = write();
        for handle in handles {
            let helper = handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            result = result.and(helper);
        }
        result
    })?;
    tracing::debug_span!("materialization_sync_leaves")
        .in_scope(|| sys::sync_staged_batch(tx))
        .context("sync staged leaves")?;
    for leaf in leaves {
        rename_noreplace(tx, &writing_name(leaf.name), tx, leaf.name)?;
    }
    Ok(())
}

/// Checks that the workspace still holds the install's old value and prepares its
/// parents. Returns the staged leaf to write, or `None` when an earlier run already
/// staged it.
fn prepare_install<'a>(
    root: &File,
    tx: &File,
    loaded: &'a LoadedInstall<'a>,
    planner: &PlannerContext,
) -> Result<Option<StagedLeaf<'a>>> {
    let install = loaded.install;
    if install.respell.is_some() {
        return Ok(None);
    }
    if !install.empty_directory {
        remove_replaced_directory(root, tx, install, planner)?;
    }
    if install.empty_directory {
        // Absent is fine: the directory is only removed once the install's intent is
        // recorded, and a recovered run may find it already gone.
        let is_directory = path_is_directory(root, &install.path)?;
        let cleared = if is_directory {
            directory_is_empty(root, &install.path)?
        } else {
            path_is_absent_in(root, &install.path)?
        };
        if !cleared {
            return Err(invalidated_install(
                install,
                format!(
                    "workspace directory {:?} changed after preflight",
                    install.path
                ),
            ));
        }
    } else if !authenticate_install_preimage(root, install, loaded.old.as_ref())? {
        if install.restore_consent {
            return Err(restore_invalidated(format!(
                "workspace path {:?} changed after preflight",
                install.path
            )));
        }
        bail!("workspace path {:?} changed after preflight", install.path);
    }
    let (leaf, expected) = match (install.new, &loaded.new, install.tombstone.as_deref()) {
        (Some(value), Some(new), None) => (
            StagedLeaf {
                name: &install.staged,
                kind: value.kind,
                source: LeafSource::Content(value.content),
            },
            new.clone(),
        ),
        (None, None, Some(marker)) => (
            StagedLeaf {
                name: &install.staged,
                kind: FileKind::Regular,
                source: LeafSource::Marker(marker),
            },
            raw_preimage(FileKind::Regular, marker),
        ),
        _ => bail!("invalid materialization operation"),
    };
    let missing = if leaf_exists(tx, leaf.name)? {
        ensure!(
            authenticate_leaf_at(tx, leaf.name, &expected)?,
            "staged transaction leaf changed before intent"
        );
        None
    } else {
        // Debris from writing this leaf when a crash stopped an earlier run.
        remove_file_if_exists(tx, &writing_name(leaf.name))?;
        Some(leaf)
    };
    ensure_parent_directories(root, &install.path)?;
    Ok(missing)
}

fn apply_or_recover_install<'a>(
    root: &File,
    tx: &File,
    install: &'a Install,
    old: Option<&RawPreimage>,
    new: Option<&RawPreimage>,
    planner: &PlannerContext,
    syncs: &mut BatchSyncs<'a>,
) -> Result<()> {
    if install.respell.is_some() {
        return Ok(());
    }
    match (install.old, install.new) {
        (None, Some(_)) => {
            let (parent, name) = open_parent(root, &install.path)?;
            let new = new.context("creation target preimage is unavailable")?;
            if leaf_exists(tx, &install.staged)? {
                if install.empty_directory {
                    if path_is_directory(root, &install.path)? {
                        if !directory_is_empty(root, &install.path)? {
                            return Err(invalidated_install(
                                install,
                                format!(
                                    "workspace directory {:?} changed after restore intent",
                                    install.path
                                ),
                            ));
                        }
                        match remove_directory_if_exists(&parent, name) {
                            Ok(()) => sys::sync_directory(&parent)?,
                            Err(error) if is_directory_not_empty(&error) => {
                                return Err(invalidated_install(
                                    install,
                                    format!(
                                        "workspace directory {:?} changed after restore intent",
                                        install.path
                                    ),
                                ));
                            }
                            Err(error) => {
                                return Err(error).with_context(|| {
                                    format!("remove observed empty directory {:?}", install.path)
                                });
                            }
                        }
                    } else if !path_is_absent_in(root, &install.path)? {
                        return Err(invalidated_install(
                            install,
                            format!(
                                "workspace directory {:?} changed after restore intent",
                                install.path
                            ),
                        ));
                    }
                } else if !path_is_absent_in(root, &install.path)? {
                    return Err(invalidated_install(
                        install,
                        format!("workspace collision while creating {:?}", install.path),
                    ));
                }
                ensure!(
                    authenticate_leaf_at(tx, &install.staged, new)?,
                    "materialized target changed externally"
                );
                rename_noreplace(tx, &install.staged, &parent, name)?;
            }
            // A rename an earlier run made in this boot may not be durable yet.
            syncs.defer(&install.path, parent)?;
            ensure!(
                authenticate_workspace_preimage_in(
                    root,
                    Path::new(&install.path),
                    new,
                    MAX_FILE_BYTES,
                )?,
                "created workspace path is missing or changed"
            );
        }
        (Some(_), Some(_)) => {
            let (parent, name) = open_parent(root, &install.path)?;
            let old = old.context("replacement preimage is unavailable")?;
            let new = new.context("replacement target preimage is unavailable")?;
            let workspace_is_old = authenticate_install_preimage(root, install, Some(old))?;
            let staged_is_new = authenticate_leaf_at(tx, &install.staged, new)?;
            if workspace_is_old && staged_is_new {
                checkpoint("before-exchange")?;
                rename_exchange(tx, &install.staged, &parent, name)?;
                checkpoint("exchanged")?;
                if !authenticate_displaced_at(tx, &install.staged, install, old)? {
                    if authenticate_workspace_preimage_in(
                        root,
                        Path::new(&install.path),
                        new,
                        MAX_FILE_BYTES,
                    )? {
                        rename_exchange(tx, &install.staged, &parent, name)?;
                        sys::sync_directory(&parent)?;
                        sys::sync_directory(tx)?;
                        return Err(invalidated_install(
                            install,
                            format!(
                                "workspace path {:?} changed during replacement; restored concurrent data",
                                install.path
                            ),
                        ));
                    }
                    sys::sync_directory(&parent)?;
                    sys::sync_directory(tx)?;
                    return Err(invalidated_install(
                        install,
                        format!(
                            "workspace path {:?} changed during replacement; preserved both values",
                            install.path
                        ),
                    ));
                }
            } else {
                if staged_is_new {
                    return Err(invalidated_install(
                        install,
                        format!(
                            "workspace path {:?} changed after replacement intent",
                            install.path
                        ),
                    ));
                }
                ensure!(
                    authenticate_workspace_preimage_in(
                        root,
                        Path::new(&install.path),
                        new,
                        MAX_FILE_BYTES
                    )? && authenticate_displaced_at(tx, &install.staged, install, old)?,
                    "ambiguous interrupted replacement for {:?}",
                    install.path
                );
            }
            // An exchange an earlier run made in this boot may not be durable yet.
            syncs.defer(&install.path, parent)?;
        }
        (Some(_), None) => {
            // A completed descendant deletion may already have removed its empty
            // plan-owned parent before a crash. Recreate that directory only as
            // transaction scaffolding; the later directory-to-file install removes
            // it after authenticating the displaced leaf.
            ensure_parent_directories(root, &install.path)?;
            let (parent, name) = open_parent(root, &install.path)?;
            let old = old.context("deletion preimage is unavailable")?;
            let marker = raw_preimage(
                FileKind::Regular,
                install
                    .tombstone
                    .as_deref()
                    .context("deletion has no tombstone")?,
            );
            let workspace_is_old = authenticate_install_preimage(root, install, Some(old))?;
            let staged_is_marker = authenticate_leaf_at(tx, &install.staged, &marker)?;
            if workspace_is_old && staged_is_marker {
                checkpoint("before-exchange")?;
                rename_exchange(tx, &install.staged, &parent, name)?;
                sys::sync_directory(&parent)?;
                sys::sync_directory(tx)?;
                checkpoint("exchanged")?;
                if !authenticate_displaced_at(tx, &install.staged, install, old)? {
                    if authenticate_workspace_preimage_in(
                        root,
                        Path::new(&install.path),
                        &marker,
                        MAX_FILE_BYTES,
                    )? {
                        rename_exchange(tx, &install.staged, &parent, name)?;
                        sys::sync_directory(&parent)?;
                        sys::sync_directory(tx)?;
                        return Err(invalidated_install(
                            install,
                            format!(
                                "workspace path {:?} changed during deletion exchange; restored concurrent data",
                                install.path
                            ),
                        ));
                    }
                    return Err(invalidated_install(
                        install,
                        format!(
                            "workspace path {:?} changed during deletion exchange; preserved both values",
                            install.path
                        ),
                    ));
                }
            } else {
                if staged_is_marker {
                    return Err(invalidated_install(
                        install,
                        format!(
                            "workspace path {:?} changed after deletion intent",
                            install.path
                        ),
                    ));
                }
                ensure!(
                    authenticate_displaced_at(tx, &install.staged, install, old)?
                        && (workspace_file_is_absent_in(root, Path::new(&install.path))?
                            || authenticate_workspace_preimage_in(
                                root,
                                Path::new(&install.path),
                                &marker,
                                MAX_FILE_BYTES
                            )?),
                    "ambiguous interrupted deletion for {:?}",
                    install.path
                );
            }
            let removed = install.staged.replacen("leaf-", "removed-", 1);
            if !leaf_exists(tx, &removed)?
                && !workspace_file_is_absent_in(root, Path::new(&install.path))?
            {
                checkpoint("before-deletion-move")?;
                rename_noreplace(&parent, name, tx, &removed)?;
                sys::sync_directory(&parent)?;
                sys::sync_directory(tx)?;
                checkpoint("deletion-unlinked")?;
            }
            if leaf_exists(tx, &removed)? {
                if !authenticate_leaf_at(tx, &removed, &marker)? {
                    if read_workspace_file_in(root, Path::new(&install.path), 0)?.is_none() {
                        rename_noreplace(tx, &removed, &parent, name)?;
                        sys::sync_directory(&parent)?;
                        sys::sync_directory(tx)?;
                        return Err(invalidated_install(
                            install,
                            format!(
                                "workspace path {:?} changed during deletion move; restored concurrent data",
                                install.path
                            ),
                        ));
                    }
                    return Err(invalidated_install(
                        install,
                        format!(
                            "workspace path {:?} changed during deletion move; preserved concurrent data",
                            install.path
                        ),
                    ));
                }
                remove_file_if_exists(tx, &removed)?;
                sys::sync_directory(tx)?;
            }
            remove_empty_owned_parents(root, &install.path, planner)?;
        }
        _ => bail!("invalid materialization operation"),
    }
    Ok(())
}

fn authenticate_displaced_at(
    directory: &File,
    name: &str,
    install: &Install,
    old: &RawPreimage,
) -> Result<bool> {
    if install.restore_consent {
        let Some(observed) = &install.observed else {
            return Ok(false);
        };
        return Ok(authenticate_preimage_at(
            directory,
            OsStr::new(name),
            observed,
            MAX_FILE_BYTES,
        )?);
    }
    authenticate_leaf_at(directory, name, old)
}

fn create_transaction(control: &File, id: Uuid) -> Result<(File, File)> {
    mkdirat_if_missing(control, TRANSACTIONS, 0o700)?;
    let transactions = open_dir_at(control, TRANSACTIONS)?;
    let name = id.to_string();
    mkdirat_new(&transactions, &name, 0o700)?;
    sys::sync_directory(&transactions)?;
    checkpoint("transaction-directory-created")?;
    let tx = open_dir_at(&transactions, &name)?;
    let progress = create_progress(&tx)?;
    sys::sync_directory(&tx)?;
    checkpoint("progress-created")?;
    Ok((tx, progress))
}

fn open_transaction(control: &File, id: Uuid) -> Result<(File, File)> {
    let transactions = open_dir_at(control, TRANSACTIONS)?;
    let tx = open_dir_at(&transactions, &id.to_string())?;
    let progress = open_progress(&tx)?;
    Ok((tx, progress))
}

fn create_progress(tx: &File) -> Result<File> {
    open_progress_with(tx, sys::Creation::New)
}

fn open_progress(tx: &File) -> Result<File> {
    open_progress_with(tx, sys::Creation::Existing)
}

fn open_progress_with(tx: &File, creation: sys::Creation) -> Result<File> {
    let file = sys::open_file_at(
        tx,
        PROGRESS_NAME,
        sys::OpenFile {
            read: true,
            write: true,
            append: true,
            creation,
            mode: 0o600,
        },
    )
    .context("open materialization progress log")?;
    ensure!(
        file.metadata()?.is_file(),
        "materialization progress log is not a regular file"
    );
    Ok(file)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ProgressState {
    /// Installs with a recorded intent, always a prefix of the plan.
    intents: usize,
    /// The first install of the last recorded batch.
    batch_start: usize,
    complete: bool,
    aborted: bool,
}

/// Records intents for a batch: every install before `end`. One record per batch
/// means a crash can only tear the last record.
fn append_install_intents(progress: &mut File, transaction_id: Uuid, end: usize) -> Result<()> {
    append_progress_record(
        progress,
        transaction_id,
        PROGRESS_OPCODE_INSTALL_INTENT,
        end,
    )
}

fn append_completion(progress: &mut File, transaction_id: Uuid, installs: usize) -> Result<()> {
    append_progress_record(progress, transaction_id, PROGRESS_OPCODE_COMPLETE, installs)
}

fn append_aborted(progress: &mut File, transaction_id: Uuid, intents: usize) -> Result<()> {
    append_progress_record(progress, transaction_id, PROGRESS_OPCODE_ABORTED, intents)
}

fn append_progress_record(
    progress: &mut File,
    transaction_id: Uuid,
    opcode: u16,
    index: usize,
) -> Result<()> {
    let fields = MaterializationProgressFields {
        opcode,
        transaction: *transaction_id.as_bytes(),
        index: u64::try_from(index)?,
    };
    let checksum = crc32fast::hash(&encode_materialization_progress_fields(&fields)?);
    let record = encode_materialization_progress_record(&fields, checksum)?;
    debug_assert_eq!(record.len(), PROGRESS_RECORD_BYTES);
    progress.write_all(&record)?;
    sys::sync_transaction_progress(progress)?;
    Ok(())
}

fn read_progress(
    progress: &mut File,
    transaction_id: Uuid,
    installs: usize,
) -> Result<ProgressState> {
    let length = usize::try_from(progress.metadata()?.len())?;
    let complete_bytes = length / PROGRESS_RECORD_BYTES * PROGRESS_RECORD_BYTES;
    // One extra full-width tail beyond the maximum valid records may be a torn
    // append and is parsed below so it receives the same final-record truncation.
    ensure!(
        complete_bytes / PROGRESS_RECORD_BYTES <= installs.saturating_add(2),
        "materialization progress exceeds install count"
    );
    progress.seek(SeekFrom::Start(0))?;
    let mut record = [0_u8; PROGRESS_RECORD_BYTES];
    let mut valid = 0usize;
    let mut state = ProgressState {
        intents: 0,
        batch_start: 0,
        complete: false,
        aborted: false,
    };
    let complete_records = complete_bytes / PROGRESS_RECORD_BYTES;
    for physical_index in 0..complete_records {
        progress.read_exact(&mut record)?;
        let fields = match validate_progress_record(&record, transaction_id, installs, state) {
            Ok(fields) => fields,
            // An interrupted append may leave a full-width record whose payload or
            // checksum never reached stable storage. Only the last physical record
            // can be such a torn append; corruption before it is unambiguously in
            // committed progress and remains a hard error.
            Err(_) if physical_index + 1 == complete_records => break,
            Err(error) => {
                return Err(error)
                    .context("materialization progress contains an invalid complete record");
            }
        };
        match fields.opcode {
            PROGRESS_OPCODE_INSTALL_INTENT => {
                state.batch_start = state.intents;
                state.intents = usize::try_from(fields.index)?;
            }
            PROGRESS_OPCODE_COMPLETE => state.complete = true,
            PROGRESS_OPCODE_ABORTED => state.aborted = true,
            _ => unreachable!("validated progress opcode"),
        }
        valid += 1;
    }
    let valid_bytes = valid * PROGRESS_RECORD_BYTES;
    if valid_bytes != length {
        progress.set_len(u64::try_from(valid_bytes)?)?;
        progress.sync_data()?;
    }
    progress.seek(SeekFrom::End(0))?;
    Ok(state)
}

fn validate_progress_record(
    record: &[u8; PROGRESS_RECORD_BYTES],
    id: Uuid,
    installs: usize,
    state: ProgressState,
) -> Result<MaterializationProgressFields> {
    let fields = decode_progress_record(record)?;
    ensure!(
        &fields.transaction == id.as_bytes(),
        "progress transaction mismatch"
    );
    let index = usize::try_from(fields.index)?;
    match fields.opcode {
        PROGRESS_OPCODE_INSTALL_INTENT => {
            ensure!(
                !state.complete && !state.aborted,
                "install intent follows terminal record"
            );
            ensure!(
                index > state.intents,
                "non-contiguous materialization progress"
            );
            ensure!(index <= installs, "too many install intents");
            ensure!(
                index - state.intents <= MAX_BATCH_INSTALLS,
                "materialization batch exceeds install limit"
            );
        }
        PROGRESS_OPCODE_COMPLETE => {
            ensure!(
                !state.complete && !state.aborted,
                "duplicate terminal record"
            );
            ensure!(
                state.intents == installs && index == installs,
                "completion record precedes all install intents"
            );
        }
        PROGRESS_OPCODE_ABORTED => {
            ensure!(
                !state.complete && !state.aborted,
                "duplicate terminal record"
            );
            ensure!(
                state.intents < installs && index == state.intents,
                "invalid aborted record"
            );
        }
        _ => bail!("invalid progress opcode"),
    }
    Ok(fields)
}

/// Decodes a progress record whose checksum matches its fields. Its transaction
/// and its place in the log are the caller's to check.
fn decode_progress_record(
    record: &[u8; PROGRESS_RECORD_BYTES],
) -> Result<MaterializationProgressFields> {
    let (fields, checksum) =
        decode_materialization_progress_record(record).context("invalid progress record")?;
    ensure!(
        crc32fast::hash(&encode_materialization_progress_fields(&fields)?) == checksum,
        "invalid progress checksum"
    );
    Ok(fields)
}

pub(crate) fn journal_exists(control: &File) -> Result<bool> {
    leaf_exists(control, JOURNAL_NAME)
}

fn read_journal(control: &File) -> Result<Option<(Journal, File)>> {
    let file = match sys::open_file_at(control, JOURNAL_NAME, sys::OpenFile::READ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).context("open materialization journal without following symlinks");
        }
    };
    ensure!(
        sys::verified_path::single_link(&file)?,
        "materialization journal is not a private single-link file"
    );
    let mut bytes = Vec::new();
    (&file)
        .take(u64::try_from(MAX_JOURNAL_BYTES)?.saturating_add(1))
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_JOURNAL_BYTES,
        "materialization journal exceeds byte limit"
    );
    let journal = serde_json::from_slice(&bytes).context("decode materialization journal")?;
    validate_journal_bounds(&journal)?;
    Ok(Some((journal, file)))
}

fn validate_journal_bounds(journal: &Journal) -> Result<()> {
    if journal.operation == Operation::Submodule {
        ensure!(
            journal.installs.is_empty() && journal.selectors.is_empty(),
            "submodule journal contains leaf operations"
        );
        return journal
            .submodule
            .as_ref()
            .context("missing submodule publication intent")?
            .validate();
    }
    ensure!(
        journal.submodule.is_none(),
        "unexpected submodule publication intent"
    );
    ensure!(
        journal.installs.len() <= MAX_SELECTED_FILES,
        "materialization journal exceeds install count"
    );
    let mut path_bytes = 0usize;
    for install in &journal.installs {
        validate_path(&install.path)?;
        if let Some(respell) = &install.respell {
            let (_, leaf) = split_leaf(&install.path);
            ensure!(
                journal.operation == Operation::Materialize
                    && (respell.mode == RespellMode::AdoptDirectory
                        || (!respell.from.is_empty()
                            && respell.from != "."
                            && respell.from != ".."
                            && respell.from != leaf
                            && !respell.from.contains(['/', '\0'])
                            && respell.from.len() <= MAX_PATH_BYTES))
                    && install.old.is_some()
                    && install.old == install.new
                    && !install.empty_directory
                    && install.tombstone.is_none(),
                "invalid journal leaf respelling"
            );
            if respell.mode == RespellMode::AdoptDirectory || !install.path.contains('/') {
                validate_path(&respell.from)?;
            }
            path_bytes = path_bytes
                .checked_add(respell.from.len())
                .context("journal path byte count overflow")?;
        }
        ensure!(
            install.staged.len() <= 64,
            "journal staged name exceeds byte limit"
        );
        ensure!(
            install
                .tombstone
                .as_ref()
                .is_none_or(|marker| marker.len() <= 128),
            "journal tombstone exceeds byte limit"
        );
        path_bytes = path_bytes
            .checked_add(install.path.len())
            .context("journal path byte count overflow")?;
        ensure!(
            path_bytes <= MAX_TOTAL_PATH_BYTES,
            "journal exceeds path byte limit"
        );
    }
    match journal.operation {
        Operation::Materialize => {
            ensure!(
                journal.selectors.is_empty(),
                "materialization journal contains restore selectors"
            );
            // A materialization clears an empty directory only for a submodule that
            // becomes a file; authentication re-derives exactly which.
            ensure!(
                journal
                    .installs
                    .iter()
                    .all(|install| !install.empty_directory
                        || (install.old.is_none() && install.new.is_some())),
                "materialization journal contains restore structure"
            );
        }
        Operation::Restore => {
            validate_selectors(&journal.selectors)?;
            ensure!(
                !journal.installs.is_empty(),
                "restore journal contains no changed installs"
            );
        }
        Operation::Submodule => unreachable!("validated separately"),
    }
    Ok(())
}

struct BoundedJournalWriter {
    bytes: Vec<u8>,
}

impl Write for BoundedJournalWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let remaining = (MAX_JOURNAL_BYTES - 1).saturating_sub(self.bytes.len());
        if buffer.len() > remaining {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "materialization journal exceeds byte limit",
            ));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_journal(journal: &Journal) -> Result<Vec<u8>> {
    validate_journal_bounds(journal)?;
    let mut writer = BoundedJournalWriter {
        bytes: Vec::with_capacity(MAX_JOURNAL_BYTES.min(64 * 1024)),
    };
    serde_json::to_writer(&mut writer, journal)
        .context("encode bounded materialization journal")?;
    writer.bytes.push(b'\n');
    Ok(writer.bytes)
}

/// Persist a submodule install in the same exclusive workspace journal as leaf
/// installs. The caller keeps its stage until this journal is durably retired.
pub(crate) fn write_submodule_intent(
    lock: &WorkspaceLock,
    metadata: &WorkspaceMetadata,
    transaction_id: Uuid,
    intent: crate::submodules::PublicationIntent,
) -> Result<File> {
    let pinned = metadata
        .materialized
        .clone()
        .context("workspace is not materialized")?;
    let journal = Journal {
        version: VERSION,
        operation: Operation::Submodule,
        transaction_id,
        workspace_id: metadata.workspace_id,
        store_id: metadata.store.store_id,
        source: Some(pinned.clone()),
        active_label: metadata.active_label.clone(),
        basis: metadata.basis,
        observed_label_binding: metadata.observed_label_binding,
        selected_frontier: metadata.selected_frontier,
        selectors: Vec::new(),
        target: pinned,
        installs: Vec::new(),
        submodule: Some(intent),
    };
    let bytes = encode_journal(&journal)?;
    write_journal_held(
        lock.control(),
        &bytes,
        Some("client.submodule-journal.install"),
    )
}

pub(crate) fn retire_submodule_intent(control: &File, journal: &File) -> Result<()> {
    let installed = sys::open_file_at(control, JOURNAL_NAME, sys::OpenFile::READ)?;
    ensure!(
        sys::same_file_handles(journal, &installed)?,
        "submodule journal changed"
    );
    let barrier = PublicationBarrier::new("client.submodule-journal.retire", journal)?;
    barrier.check_directory(control)?;
    sys::remove_file_at(control, JOURNAL_NAME)?;
    barrier.mutated();
    barrier.sync_directory(control)?;
    barrier.finish()?.acknowledge();
    Ok(())
}

fn write_journal(control: &File, bytes: &[u8]) -> Result<()> {
    write_journal_held(control, bytes, None).map(|_| ())
}

fn write_journal_held(control: &File, bytes: &[u8], site: Option<&'static str>) -> Result<File> {
    let temporary_name = format!(".materialization-{}.tmp", Uuid::now_v7());
    let mut temporary = create_regular_at(control, &temporary_name, 0o600)?;
    let result = (|| {
        temporary.write_all(bytes)?;
        if let Some(site) = site {
            // The terminal flush also persists the quiesced file data on Darwin.
            #[cfg(not(target_os = "macos"))]
            temporary.sync_all()?;
            let barrier = PublicationBarrier::new(site, &temporary)?;
            barrier.check_directory(control)?;
            rename_noreplace(control, &temporary_name, control, JOURNAL_NAME)?;
            barrier.mutated();
            barrier.sync_directory(control)?;
            barrier.finish()?.acknowledge();
        } else {
            temporary.sync_all()?;
            rename_noreplace(control, &temporary_name, control, JOURNAL_NAME)?;
            sys::sync_directory(control)?;
            sys::finish_directory_barrier(&temporary)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = remove_file_if_exists(control, &temporary_name);
    }
    result.map(|()| temporary)
}

fn abort_restore(
    control: &File,
    repository: &LocalRepository,
    tx: &File,
    progress: &mut File,
    journal: &Journal,
) -> Result<()> {
    ensure!(
        journal.operation == Operation::Restore,
        "cannot abort materialization"
    );
    let state = read_progress(progress, journal.transaction_id, journal.installs.len())?;
    if !state.aborted {
        append_aborted(progress, journal.transaction_id, state.intents)?;
        checkpoint("abort-persisted")?;
    }
    cleanup_aborted(control, repository, journal, tx, state.intents)
}

fn cleanup_aborted(
    control: &File,
    repository: &LocalRepository,
    journal: &Journal,
    tx: &File,
    intents: usize,
) -> Result<()> {
    let progress = open_progress(tx)?;
    sys::sync_transaction_progress(&progress)?;
    // A batch is staged in full before its intents are appended. Consequently the
    // intended prefix may have apply debris, and the batch after it (at most
    // `MAX_BATCH_INSTALLS` operations) may have authenticated staged targets and
    // writing debris. Later operation names are never authorized by an abort record.
    for (index, install) in journal
        .installs
        .iter()
        .take(intents.saturating_add(MAX_BATCH_INSTALLS))
        .enumerate()
    {
        if index >= intents {
            remove_file_if_exists(tx, &writing_name(&install.staged))?;
        }
        if leaf_exists(tx, &install.staged)? {
            let is_staged_target = match install.new {
                Some(target) => authenticate_leaf_at(
                    tx,
                    &install.staged,
                    &value_preimage(&repository.content, target)?,
                )?,
                None => false,
            };
            let is_tombstone = match install.tombstone.as_deref() {
                Some(marker) => authenticate_leaf_at(
                    tx,
                    &install.staged,
                    &raw_preimage(FileKind::Regular, marker),
                )?,
                None => false,
            };
            let is_displaced_preimage = if index < intents {
                match &install.observed {
                    Some(observed) => authenticate_preimage_at(
                        tx,
                        OsStr::new(&install.staged),
                        observed,
                        MAX_FILE_BYTES,
                    )?,
                    None => false,
                }
            } else {
                false
            };
            ensure!(
                is_staged_target || is_tombstone || is_displaced_preimage,
                "refusing to remove unauthenticated aborted restore debris for {:?}",
                install.path
            );
            remove_file_if_exists(tx, &install.staged)?;
            sys::sync_directory(tx)?;
            checkpoint("aborted-preimage-unlinked")?;
        }
        if index >= intents {
            continue;
        }
        let removed = install.staged.replacen("leaf-", "removed-", 1);
        if leaf_exists(tx, &removed)? {
            let marker = install
                .tombstone
                .as_deref()
                .context("aborted deletion debris has no tombstone")?;
            ensure!(
                authenticate_leaf_at(tx, &removed, &raw_preimage(FileKind::Regular, marker))?,
                "refusing to remove unauthenticated aborted deletion debris for {:?}",
                install.path
            );
            remove_file_if_exists(tx, &removed)?;
            sys::sync_directory(tx)?;
            checkpoint("aborted-removed-unlinked")?;
        }
    }
    ensure_progress_only(tx)?;
    remove_file_if_exists(control, JOURNAL_NAME)?;
    sys::sync_directory(control)?;
    sys::finish_directory_barrier(&progress)?;
    checkpoint("aborted-journal-unlinked")?;
    cleanup_abandoned_transaction(control, journal.transaction_id, tx)
}

/// Remove authenticated displaced leaves only after durable commit (the progress
/// completion record), then remove the journal that makes the transaction
/// recoverable.
fn cleanup_committed(
    control: &File,
    repository: &LocalRepository,
    journal: &Journal,
    tx: &File,
) -> Result<()> {
    let mut progress = open_progress(tx)?;
    ensure!(
        read_progress(
            &mut progress,
            journal.transaction_id,
            journal.installs.len()
        )?
        .complete,
        "refusing cleanup before durable completion"
    );
    sys::sync_transaction_progress(&progress)?;
    for install in &journal.installs {
        match install.old {
            Some(old) if leaf_exists(tx, &install.staged)? => {
                let old = value_preimage(&repository.content, old)?;
                ensure!(
                    authenticate_displaced_at(tx, &install.staged, install, &old)?,
                    "displaced preimage for {:?} changed",
                    install.path
                );
                remove_file_if_exists(tx, &install.staged)?;
                checkpoint("staged-preimage-unlinked")?;
            }
            _ => {}
        }
    }
    sys::sync_directory(tx)?;
    ensure_progress_only(tx)?;
    remove_file_if_exists(control, JOURNAL_NAME)?;
    checkpoint("journal-unlinked")?;
    sys::sync_directory(control)?;
    sys::finish_directory_barrier(&progress)?;
    checkpoint("journal-unlink-durable")?;
    cleanup_abandoned_transaction(control, journal.transaction_id, tx)
}

fn cleanup_abandoned_transaction(control: &File, transaction_id: Uuid, tx: &File) -> Result<()> {
    remove_file_if_exists(tx, PROGRESS_NAME)?;
    sys::sync_directory(tx)?;
    let transactions = open_dir_at(control, TRANSACTIONS)?;
    remove_directory_if_exists(&transactions, &transaction_id.to_string())?;
    sys::sync_directory(&transactions)?;
    Ok(())
}

/// Remove only bounded, structurally authenticated debris from transactions
/// that crashed before their journal was published. Such a transaction is
/// either empty (the directory was made durable before progress creation) or
/// contains exactly the newly-created, empty progress log. Staging starts only
/// after journal publication. Any other entry is preserved and fails closed.
fn cleanup_orphan_transactions(control: &File) -> Result<()> {
    let Some(transactions) = open_dir_at_optional(control, TRANSACTIONS)? else {
        return Ok(());
    };
    let entries = sys::read_open_directory(&transactions)
        .context("list the transactions directory")?
        .take(MAX_ORPHAN_TRANSACTIONS + 1)
        .collect::<io::Result<Vec<_>>>()?;
    ensure!(
        entries.len() <= MAX_ORPHAN_TRANSACTIONS,
        "too many orphan materialization transactions to inspect safely"
    );
    for name in entries {
        let name = name
            .to_str()
            .context("non-UTF-8 transaction directory name")?;
        let id = Uuid::parse_str(name).context("unexpected materialization transaction entry")?;
        let tx = open_dir_at(&transactions, name)?;
        match orphan_transaction_shape(&tx)? {
            OrphanTransactionShape::Empty => {}
            OrphanTransactionShape::EmptyProgress => {
                let mut progress = open_progress(&tx)?;
                let length = usize::try_from(progress.metadata()?.len())?;
                if length != 0 {
                    ensure!(
                        length % PROGRESS_RECORD_BYTES == 0,
                        "orphan materialization transaction has torn progress"
                    );
                    progress.seek(SeekFrom::End(-(PROGRESS_RECORD_BYTES as i64)))?;
                    let mut terminal = [0_u8; PROGRESS_RECORD_BYTES];
                    progress.read_exact(&mut terminal)?;
                    let terminal = decode_progress_record(&terminal)
                        .context("orphan materialization transaction is not durably terminal")?;
                    let count = usize::try_from(terminal.index)?;
                    let installs = match terminal.opcode {
                        PROGRESS_OPCODE_COMPLETE => count,
                        // The journal is gone, so its total install count is unavailable.
                        // One more than the authenticated intent prefix is a safe bound
                        // that validates the abort terminal without authorizing debris.
                        PROGRESS_OPCODE_ABORTED => count.saturating_add(1),
                        _ => bail!("orphan materialization transaction has no terminal record"),
                    };
                    let state = read_progress(&mut progress, id, installs)?;
                    // Reading truncates a torn final record; a terminal record that
                    // survives intact leaves the log at its full length.
                    ensure!(
                        (state.complete || state.aborted)
                            && usize::try_from(progress.metadata()?.len())? == length,
                        "orphan materialization transaction is not durably terminal"
                    );
                }
                // A previous process may have unlinked the journal but died
                // before flushing that unlink. Repeat the barrier before giving
                // up the progress record that a surviving journal requires.
                sys::sync_directory(control)?;
                sys::finish_directory_barrier(&progress)?;
            }
        }
        cleanup_abandoned_transaction(control, id, &tx)?;
    }
    Ok(())
}

fn authenticate_replaced_directory(
    root: &File,
    path: &str,
    replacement: &ReplacedDirectoryPlan,
    restore_consent: bool,
) -> Result<()> {
    ensure!(
        !replacement.expected_leaves.is_empty(),
        "replacement directory has no tracked descendants"
    );
    let (parent, name) = open_parent(root, path)?;
    let directory = open_dir_at(&parent, name)?;
    inventory_directory(&directory, path, replacement, restore_consent, 0)
}

fn inventory_directory(
    directory: &File,
    path: &str,
    expected: &ReplacedDirectoryPlan,
    restore_consent: bool,
    depth: usize,
) -> Result<()> {
    // Each level holds a directory handle and a streaming enumerator. Refuse
    // before acquiring more than 64 of those descriptors at once.
    const MAX_INVENTORY_DEPTH: usize = 32;
    ensure!(
        depth < MAX_INVENTORY_DEPTH,
        "replacement directory exceeds the {MAX_INVENTORY_DEPTH}-level inventory limit"
    );
    for name in sys::read_open_directory(directory).context("inventory replacement directory")? {
        let name = name?
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF-8 entry in replacement directory"))?;
        let relative = format!("{path}/{name}");
        let kind = sys::entry_kind_at(directory, &name)?.with_context(|| {
            format!("workspace entry {relative:?} disappeared during inventory")
        })?;
        if kind == sys::EntryKind::Directory {
            if !expected.expected_directories.contains(relative.as_str()) {
                return Err(structural_inventory_invalidated(
                    path,
                    &relative,
                    restore_consent,
                ));
            }
            let child = open_dir_at(directory, &name)?;
            inventory_directory(&child, &relative, expected, restore_consent, depth + 1)?;
        } else if !expected.expected_leaves.contains(relative.as_str()) {
            return Err(structural_inventory_invalidated(
                path,
                &relative,
                restore_consent,
            ));
        }
    }
    Ok(())
}

fn structural_inventory_invalidated(
    directory: &str,
    entry: &str,
    restore_consent: bool,
) -> anyhow::Error {
    let message = format!(
        "refusing to replace workspace directory {directory:?} containing untracked entry {entry:?}"
    );
    if restore_consent {
        restore_invalidated(message)
    } else {
        anyhow::anyhow!(message)
    }
}

fn directory_is_empty(root: &File, path: &str) -> Result<bool> {
    let (parent, name) = open_parent(root, path)?;
    let directory = open_dir_at(&parent, name)?;
    Ok(sys::read_open_directory(&directory)?
        .next()
        .transpose()?
        .is_none())
}

fn path_is_directory(root: &File, path: &str) -> Result<bool> {
    let mut directory = root.try_clone()?;
    let mut components = path.split('/').peekable();
    while let Some(component) = components.next() {
        if components.peek().is_none() {
            return entry_is_directory(&directory, component);
        }
        match sys::open_directory_at(&directory, component) {
            Ok(next) => directory = next,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(false);
            }
            Err(error) => {
                // Some Unix filesystems report ELOOP rather than ENOTDIR when
                // O_DIRECTORY | O_NOFOLLOW encounters a symlink.
                if sys::entry_kind_at(&directory, component)? == Some(sys::EntryKind::Symlink) {
                    return Ok(false);
                }
                return Err(error)
                    .context("inspect workspace directory without following symlinks");
            }
        }
    }
    Ok(false)
}

fn entry_is_directory(parent: &File, name: &str) -> Result<bool> {
    Ok(sys::entry_kind_at(parent, name)? == Some(sys::EntryKind::Directory))
}

fn is_directory_not_empty(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(sys::is_directory_not_empty)
}

fn remove_replaced_directory(
    root: &File,
    _tx: &File,
    install: &Install,
    planner: &PlannerContext,
) -> Result<()> {
    if install.old.is_some() || install.new.is_none() || !path_is_directory(root, &install.path)? {
        return Ok(());
    }
    ensure!(
        planner
            .replaced_directories
            .contains_key(install.path.as_str()),
        "refusing to remove an unauthenticated workspace directory {:?}",
        install.path
    );
    // Descendants have already been durably exchanged into transaction leaves at
    // this point. A nonempty directory is therefore preserved and recovery retains
    // those leaves rather than deleting concurrent workspace data.
    let (parent, name) = open_parent(root, &install.path)?;
    checkpoint("before-replaced-directory-removal")?;
    match remove_directory_if_exists(&parent, name) {
        Ok(()) => sys::sync_directory(&parent)?,
        Err(error) if is_directory_not_empty(&error) => {
            return Err(invalidated_install(
                install,
                format!(
                    "refusing to replace nonempty workspace directory {:?}",
                    install.path
                ),
            ));
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("remove authenticated empty directory {:?}", install.path)
            });
        }
    }
    Ok(())
}

fn remove_empty_owned_parents(root: &File, path: &str, planner: &PlannerContext) -> Result<()> {
    let mut parent = Path::new(path).parent();
    while let Some(relative_path) = parent {
        if relative_path.as_os_str().is_empty() {
            break;
        }
        let relative = relative_path
            .to_str()
            .context("non-UTF-8 materialization parent")?;
        if !planner.source_directories.contains(relative)
            || planner.target_directories.contains(relative)
        {
            break;
        }
        let (directory, name) = open_parent(root, relative)?;
        match remove_directory_if_exists(&directory, name) {
            Ok(()) => sys::sync_directory(&directory)?,
            Err(error) if is_directory_not_empty(&error) => break,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("remove empty plan-owned directory {relative:?}"));
            }
        }
        parent = relative_path.parent();
    }
    Ok(())
}

fn ensure_parent_directories(root: &File, path: &str) -> Result<()> {
    let mut directory = root.try_clone()?;
    let components = path.split('/').collect::<Vec<_>>();
    for component in &components[..components.len() - 1] {
        match open_dir_at_optional(&directory, component)? {
            Some(next) => directory = next,
            None => {
                mkdirat_new(&directory, component, 0o755)?;
                sys::sync_directory(&directory)?;
                directory = open_dir_at(&directory, component)?;
            }
        }
    }
    Ok(())
}

fn open_parent<'a>(root: &File, path: &'a str) -> Result<(File, &'a str)> {
    let mut components = path.split('/').collect::<Vec<_>>();
    let name = components.pop().context("empty materialization path")?;
    let mut directory = root.try_clone()?;
    for component in components {
        directory = open_dir_at(&directory, component)?;
    }
    Ok((directory, name))
}

fn rename_noreplace(
    source: &File,
    source_name: &str,
    destination: &File,
    destination_name: &str,
) -> Result<()> {
    sys::rename_at(
        source,
        source_name,
        destination,
        destination_name,
        sys::Rename::NoReplace,
    )
    .context("install without replacement")
}

fn rename_exchange(
    source: &File,
    source_name: &str,
    destination: &File,
    destination_name: &str,
) -> Result<()> {
    sys::rename_at(
        source,
        source_name,
        destination,
        destination_name,
        sys::Rename::Exchange,
    )
    .context("exchange workspace leaf")
}

fn open_directory(path: &Path) -> Result<File> {
    sys::open_directory(path).context("open directory without following symlinks")
}

fn open_dir_at(directory: &File, name: &str) -> Result<File> {
    open_dir_at_optional(directory, name)?.context("required directory is missing")
}

fn open_dir_at_optional(directory: &File, name: &str) -> Result<Option<File>> {
    match sys::open_directory_at(directory, name) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("open child directory without following symlinks"),
    }
}

fn mkdirat_new(directory: &File, name: &str, mode: u32) -> Result<()> {
    sys::make_directory_at(directory, name, mode).context("create workspace directory")
}

fn mkdirat_if_missing(directory: &File, name: &str, mode: u32) -> Result<()> {
    match mkdirat_new(directory, name, mode) {
        Ok(()) => sys::sync_directory(directory).map_err(Into::into),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::AlreadyExists) =>
        {
            open_dir_at(directory, name)?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn create_regular_at(directory: &File, name: &str, mode: u32) -> Result<File> {
    let how = sys::OpenFile {
        read: false,
        write: true,
        append: false,
        creation: sys::Creation::New,
        mode,
    };
    sys::open_file_at(directory, name, how).context("create private materialization file")
}

fn create_leaf_at(
    directory: &File,
    name: &str,
    leaf: &StagedLeaf<'_>,
    content: &ContentStore,
) -> Result<()> {
    match (leaf.kind, &leaf.source) {
        (FileKind::Symlink, LeafSource::Content(id)) => {
            let target = content.get_bounded(*id, 4_095)?;
            sys::symlink_at(&target, directory, name).context("stage symlink")?;
        }
        (FileKind::Symlink, LeafSource::Marker(_)) => bail!("a tombstone is a regular file"),
        (FileKind::GitSubmodule, _) => bail!("a submodule is a directory, never a staged leaf"),
        (kind, source) => {
            let mode = if kind == FileKind::Executable {
                0o755
            } else {
                0o644
            };
            let mut file = create_regular_at(directory, name, mode)?;
            match source {
                LeafSource::Marker(marker) => file.write_all(marker)?,
                LeafSource::Content(id) => copy_content(content.reader(*id)?, &mut file)?,
            }
            if !sys::BATCH_STAGING_FLUSH {
                file.sync_all().context("sync a staged leaf")?;
            }
        }
    }
    Ok(())
}

/// Streams a blob into `file` through fixed scratch, so staging holds no more of it
/// than its reader does. The reader checks the blob's ID, so a corrupt store fails
/// the write.
fn copy_content(mut reader: ContentReader, file: &mut File) -> Result<()> {
    let mut scratch = [0_u8; STAGING_SCRATCH_BYTES];
    loop {
        let read = reader.read(&mut scratch)?;
        #[cfg(test)]
        TEST_PEAK_READER_HELD_BYTES.fetch_max(reader.held_bytes(), Ordering::Relaxed);
        if read == 0 {
            return Ok(());
        }
        file.write_all(&scratch[..read])?;
    }
}

/// Whether the transaction leaf `name` is exactly `expected`. A leaf of another
/// type, or one too large to be a materialized file, is not; a regular file of
/// another kind or length is not read.
fn authenticate_leaf_at(directory: &File, name: &str, expected: &RawPreimage) -> Result<bool> {
    match authenticate_preimage_at(directory, OsStr::new(name), expected, MAX_FILE_BYTES) {
        Ok(matches) => Ok(matches),
        Err(WorkspaceFileError::UnsupportedFileType | WorkspaceFileError::TooLarge { .. }) => {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

fn leaf_exists(directory: &File, name: &str) -> Result<bool> {
    Ok(sys::entry_kind_at(directory, name)?.is_some())
}

enum OrphanTransactionShape {
    Empty,
    EmptyProgress,
}

fn orphan_transaction_shape(directory: &File) -> Result<OrphanTransactionShape> {
    let mut entries =
        sys::read_open_directory(directory).context("list a materialization transaction")?;
    let first = entries.next().transpose()?;
    let second = entries.next().transpose()?;
    match (first, second) {
        (None, None) => Ok(OrphanTransactionShape::Empty),
        (Some(name), None) if name == PROGRESS_NAME => Ok(OrphanTransactionShape::EmptyProgress),
        _ => bail!("materialization transaction contains unexpected debris"),
    }
}

fn ensure_progress_only(directory: &File) -> Result<()> {
    let mut entries =
        sys::read_open_directory(directory).context("list a materialization transaction")?;
    let only = entries
        .next()
        .transpose()?
        .is_some_and(|name| name == PROGRESS_NAME)
        && entries.next().is_none();
    ensure!(
        only,
        "materialization transaction contains unexpected debris"
    );
    Ok(())
}

fn remove_file_if_exists(directory: &File, name: &str) -> Result<()> {
    ignore_not_found(sys::remove_file_at(directory, name))
}

fn remove_directory_if_exists(directory: &File, name: &str) -> Result<()> {
    ignore_not_found(sys::remove_directory_at(directory, name))
}

fn ignore_not_found(result: io::Result<()>) -> Result<()> {
    match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// A point where a test may interrupt or pause the process (the
/// `WHEAT_TEST_MATERIALIZATION_*` variables). Other workspace operations with crash
/// points use it too.
pub(crate) fn checkpoint(name: &str) -> Result<()> {
    let fail_selected = std::env::var_os(TEST_CHECKPOINT_ENV);
    let pause_selected = std::env::var_os(TEST_PAUSE_ENV);
    if fail_selected.as_deref() != Some(OsStr::new(name))
        && pause_selected.as_deref() != Some(OsStr::new(name))
    {
        return Ok(());
    }
    let occurrence = CHECKPOINT_OCCURRENCE.fetch_add(1, Ordering::Relaxed) + 1;
    let requested = std::env::var(TEST_CHECKPOINT_OCCURRENCE_ENV)
        .ok()
        .map(|value| {
            value
                .parse::<usize>()
                .context("invalid checkpoint occurrence")
        })
        .transpose()?
        .unwrap_or(1);
    if occurrence != requested {
        return Ok(());
    }
    if pause_selected.as_deref() == Some(OsStr::new(name)) {
        let pause_file = std::env::var_os(TEST_PAUSE_FILE_ENV)
            .context("materialization pause requires a pause file")?;
        let reached = std::path::PathBuf::from(&pause_file).with_extension("reached");
        fs::write(&reached, b"reached\n")?;
        while Path::new(&pause_file).exists() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    if fail_selected.as_deref() != Some(OsStr::new(name)) {
        return Ok(());
    }
    let mode = std::env::var(TEST_CHECKPOINT_MODE_ENV);
    match mode.as_deref() {
        Ok("exit") => sys::exit_immediately(86),
        Ok("sigkill") => sys::kill_self(),
        Ok(other) => bail!("invalid checkpoint failure mode {other:?}"),
        Err(std::env::VarError::NotPresent) => {
            bail!("injected materialization interruption after {name}")
        }
        Err(error) => bail!("read checkpoint failure mode: {error}"),
    }
}

/// Materializes a resolved frontier into the workspace at `workspace`.
pub fn materialize_resolved(
    workspace: &Path,
    explicit_store: Option<&Path>,
    label: Option<String>,
    resolved: crate::frontier_service::ResolvedFrontier,
    dot_git: DotGitGate,
) -> Result<(ViewId, std::path::PathBuf)> {
    let mut context = crate::discovery::resolve_context(workspace, explicit_store)?;
    let repository = crate::local::open(&context.store_root)?;
    let view = resolved.effective_view();
    let materialized = crate::local::runtime()?.block_on(materialize(
        &context.root,
        &repository,
        &mut context.workspace,
        resolved.head,
        label,
        resolved.basis,
        resolved.selected_frontier,
        resolved.tree,
        dot_git,
    ));
    if let Err(error) = materialized {
        // The workspace already exists, so running the same command again would
        // fail; say how to finish this one instead.
        if matches!(
            error.downcast_ref::<crate::outcome::CliFailure>(),
            Some(crate::outcome::CliFailure::DotGitPaths(_))
        ) {
            return Err(crate::outcome::CliFailure::dot_git(format!(
                "{error}\nthe workspace {} is set up but its files were not written; \
                 to write them, run `wheat --workspace {} materialize --allow-dot-git`",
                context.root.display(),
                context.root.display()
            )));
        }
        return Err(error);
    }
    Ok((view, context.root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_and_unsafe_paths_are_rejected() {
        for path in [
            "",
            "/x",
            "../x",
            "a/../x",
            ".wheat/x",
            ".WHEAT/x",
            ".wheat-git/x",
            ".Wheat-Git/x",
            "repository.head",
            "repository.lock",
            "storage/x",
        ] {
            assert!(validate_path(path).is_err(), "{path:?}");
        }
        validate_path("src/main.rs").unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn materialization_paths_stay_in_the_locked_root() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("workspace");
        let moved = scratch.path().join("original");
        fs::create_dir_all(path.join(".wheat")).unwrap();
        fs::write(path.join("leaf"), b"original").unwrap();
        let lock = WorkspaceLock::acquire(&path).unwrap();
        fs::rename(&path, &moved).unwrap();
        fs::create_dir_all(path.join(".wheat")).unwrap();
        fs::write(path.join("leaf"), b"replacement").unwrap();

        let root = lock.root();
        assert!(
            authenticate_workspace_preimage_in(
                root,
                Path::new("leaf"),
                &raw_preimage(FileKind::Regular, b"original"),
                64,
            )
            .unwrap()
        );
        ensure_parent_directories(root, "new/leaf").unwrap();
        assert!(moved.join("new").is_dir());
        assert!(!path.join("new").exists());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn journal_and_transaction_stay_in_the_locked_control_directory() {
        let root = tempfile::tempdir().unwrap();
        let control_path = root.path().join(".wheat");
        let moved = root.path().join("original-control");
        fs::create_dir(&control_path).unwrap();
        let lock = WorkspaceLock::acquire(root.path()).unwrap();
        fs::rename(&control_path, &moved).unwrap();
        fs::create_dir(&control_path).unwrap();
        fs::write(control_path.join(JOURNAL_NAME), b"replacement").unwrap();

        let control = lock.control();
        let id = Uuid::now_v7();
        let (tx, _progress) = create_transaction(control, id).unwrap();
        assert!(!journal_exists(control).unwrap());
        write_journal(control, b"original").unwrap();
        assert_eq!(fs::read(moved.join(JOURNAL_NAME)).unwrap(), b"original");
        assert_eq!(
            fs::read(control_path.join(JOURNAL_NAME)).unwrap(),
            b"replacement"
        );
        assert!(open_transaction(control, id).is_ok());
        remove_file_if_exists(control, JOURNAL_NAME).unwrap();
        cleanup_abandoned_transaction(control, id, &tx).unwrap();
        assert!(!moved.join(TRANSACTIONS).join(id.to_string()).exists());
        assert!(!control_path.join(TRANSACTIONS).exists());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn replacement_inventory_refuses_a_symlinked_directory() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("actual/nested")).unwrap();
        fs::write(root.path().join("actual/nested/leaf"), b"outside").unwrap();
        symlink("actual", root.path().join("alias")).unwrap();
        let expected = ReplacedDirectoryPlan {
            expected_leaves: HashSet::from(["alias/nested/leaf"]),
            expected_directories: HashSet::from(["alias/nested"]),
            first_descendant_operation: 0,
        };
        assert!(
            authenticate_replaced_directory(
                &open_directory(root.path()).unwrap(),
                "alias",
                &expected,
                false
            )
            .is_err()
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn directory_probe_does_not_follow_an_intermediate_symlink() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("actual/nested/leaf")).unwrap();
        symlink("actual", root.path().join("alias")).unwrap();
        let directory = open_directory(root.path()).unwrap();
        assert!(path_is_directory(&directory, "actual/nested/leaf").unwrap());
        assert!(!path_is_directory(&directory, "alias/nested/leaf").unwrap());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn batch_sync_bounds_retained_directory_handles() {
        let root = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..MAX_BATCH_INSTALLS)
            .map(|i| format!("{i}/leaf"))
            .collect();
        let mut syncs = BatchSyncs::default();
        let before = open_descriptors();
        // Each open has an independent descriptor, even for the same test directory.
        for path in &paths {
            syncs
                .defer(path, open_directory(root.path()).unwrap())
                .unwrap();
            assert!(open_descriptors() <= before + 64);
        }
        syncs.flush(&open_directory(root.path()).unwrap()).unwrap();
        assert_eq!(open_descriptors(), before);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn open_descriptors() -> usize {
        #[cfg(target_os = "linux")]
        let directory = "/proc/self/fd";
        #[cfg(target_os = "macos")]
        let directory = "/dev/fd";
        std::fs::read_dir(directory).unwrap().count()
    }

    /// Listing a transaction directory closes its duplicate descriptor even when the
    /// listing fails. A regular file in place of the directory makes it fail.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn transaction_listing_closes_its_descriptor_on_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("not-a-directory");
        std::fs::write(&path, b"").unwrap();
        let file = File::open(&path).unwrap();

        let before = open_descriptors();
        for _ in 0..8 {
            assert!(ensure_progress_only(&file).is_err());
            assert!(orphan_transaction_shape(&file).is_err());
        }
        assert_eq!(open_descriptors(), before);

        // And on success.
        let transaction = File::open(directory.path()).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(directory.path().join(PROGRESS_NAME), b"").unwrap();
        let before = open_descriptors();
        ensure_progress_only(&transaction).unwrap();
        assert_eq!(open_descriptors(), before);
    }

    /// Sizing a regular file reads only stored length metadata: a delta whose base is
    /// gone still sizes, although reading it would fail. Symlink targets are still read
    /// and checked.
    #[test]
    fn materializable_length_sizes_files_without_reading_them() {
        let directory = tempfile::tempdir().unwrap();
        let content = ContentStore::new(directory.path());
        let base = (0..200)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let target = format!("{base}one more line\n");
        let base_id = content.put(base.as_bytes()).unwrap();
        let target = wheat_core::VerifiedContent::new(target.as_bytes());
        let target_id = target.id();
        content.put_with_base(target, base_id).unwrap();
        std::fs::remove_file(content.path(base_id)).unwrap();
        let regular = |content| FileValue {
            content,
            kind: FileKind::Regular,
        };
        assert!(content.get(target_id).is_err());
        assert_eq!(
            materializable_length(&content, regular(target_id)).unwrap(),
            target.len() as u64
        );

        let symlink = |bytes: &[u8]| FileValue {
            content: content.put(bytes).unwrap(),
            kind: FileKind::Symlink,
        };
        assert_eq!(
            materializable_length(&content, symlink(b"../target")).unwrap(),
            9
        );
        for bad in [&b""[..], b"a\0b", &[b'a'; 4_096]] {
            let error = materializable_length(&content, symlink(bad)).unwrap_err();
            assert!(
                error.to_string().contains("symlink target"),
                "{bad:?}: {error}"
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn recovery_rebarriers_journal_and_visible_target_before_completion_and_cleanup() {
        use wheat_store::publication_fault::capture;

        let store = tempfile::tempdir().unwrap();
        crate::local::initialize(store.path()).unwrap();
        let identity = crate::workspace_metadata::StoreMetadata::create(store.path()).unwrap();
        let repository = crate::local::open(store.path()).unwrap();
        let rt = crate::local::runtime().unwrap();
        let head = repository.heads.read().unwrap();
        let basis = wheat_core::Repository::new(wheat_core::Tree::new())
            .base_view()
            .id;
        let reader = wheat_store::RepositoryReader::new(&repository.objects, &repository.content);
        let tree = rt.block_on(reader.view(basis)).unwrap().tree;
        let root = tempfile::tempdir().unwrap();
        let mut metadata = WorkspaceMetadata::new(
            store.path().to_owned(),
            identity.store_id,
            Some("main".into()),
            basis,
            None,
        );
        metadata.initialize(root.path()).unwrap();
        let lock = WorkspaceLock::acquire(root.path()).unwrap();
        let control = lock.control();
        let id = Uuid::now_v7();
        let journal = Journal {
            version: VERSION,
            operation: Operation::Materialize,
            transaction_id: id,
            workspace_id: metadata.workspace_id,
            store_id: identity.store_id,
            source: None,
            active_label: metadata.active_label.clone(),
            basis,
            observed_label_binding: basis,
            selected_frontier: None,
            selectors: Vec::new(),
            target: MaterializedState {
                repository_head: head.into(),
                view: basis,
                tree,
            },
            installs: Vec::new(),
            submodule: None,
        };
        let (tx, mut progress) = create_transaction(control, id).unwrap();
        write_journal(control, &encode_journal(&journal).unwrap()).unwrap();
        publish_target(control, &mut metadata, &journal).unwrap();
        let directory_sync = if cfg!(target_os = "macos") {
            "durability.fsync"
        } else {
            "durability.directory-sync"
        };
        for (cut, site) in [
            directory_sync,
            "durability.device-flush",
            directory_sync,
            "durability.device-flush",
        ]
        .into_iter()
        .enumerate()
        {
            let (result, sites) = capture(Some(cut), || {
                rt.block_on(recover_locked(
                    root.path(),
                    &lock,
                    &repository,
                    &mut metadata,
                ))
            });
            assert_eq!(sites.get(cut), Some(&site), "{sites:?}");
            result.unwrap_err();
            assert!(journal_exists(control).unwrap());
            assert!(!read_progress(&mut progress, id, 0).unwrap().complete);
            assert_eq!(
                lock.read_metadata(root.path()).unwrap().materialized,
                Some(journal.target.clone())
            );
        }
        rt.block_on(recover_locked(
            root.path(),
            &lock,
            &repository,
            &mut metadata,
        ))
        .unwrap();
        assert!(!journal_exists(control).unwrap());
        assert!(read_progress(&mut progress, id, 0).unwrap().complete);
        drop(tx);
    }

    #[test]
    fn progress_log_is_fixed_width_and_recovers_a_torn_tail() {
        let root = tempfile::tempdir().unwrap();
        let tx = open_directory(root.path()).unwrap();
        let id = Uuid::now_v7();
        let mut progress = create_progress(&tx).unwrap();
        append_install_intents(&mut progress, id, 2).unwrap();
        append_install_intents(&mut progress, id, 5).unwrap();
        progress.write_all(b"torn").unwrap();
        progress.sync_data().unwrap();

        assert_eq!(
            read_progress(&mut progress, id, 6).unwrap(),
            ProgressState {
                intents: 5,
                batch_start: 2,
                complete: false,
                aborted: false
            }
        );
        assert_eq!(
            progress.metadata().unwrap().len(),
            u64::try_from(2 * PROGRESS_RECORD_BYTES).unwrap()
        );
    }

    #[test]
    fn progress_log_truncates_a_corrupt_final_full_width_record() {
        let root = tempfile::tempdir().unwrap();
        let tx = open_directory(root.path()).unwrap();
        let id = Uuid::now_v7();
        let mut progress = create_progress(&tx).unwrap();
        append_install_intents(&mut progress, id, 2).unwrap();
        append_install_intents(&mut progress, id, 5).unwrap();
        let path = root.path().join(PROGRESS_NAME);
        let mut corruptor = fs::OpenOptions::new().write(true).open(path).unwrap();
        corruptor
            .seek(SeekFrom::Start(
                u64::try_from(2 * PROGRESS_RECORD_BYTES - 4).unwrap(),
            ))
            .unwrap();
        corruptor.write_all(&[0, 0, 0, 0]).unwrap();
        corruptor.sync_data().unwrap();
        drop(corruptor);

        assert_eq!(
            read_progress(&mut progress, id, 6).unwrap(),
            ProgressState {
                intents: 2,
                batch_start: 0,
                complete: false,
                aborted: false
            }
        );
        assert_eq!(
            progress.metadata().unwrap().len(),
            u64::try_from(PROGRESS_RECORD_BYTES).unwrap()
        );
    }

    #[test]
    fn journal_respelling_requires_the_unchanged_leaf_in_both_trees() {
        let value = FileValue {
            content: ContentId::of(b"value"),
            kind: FileKind::Regular,
        };
        let mut canonical = initial_installs(vec![
            TreeFile {
                path: "dir/OLD".into(),
                value,
            },
            TreeFile {
                path: "dir/old".into(),
                value,
            },
        ]);
        canonical[0].old = canonical[0].new.take();
        let mut renamed = canonical[1].clone();
        renamed.old = Some(value);
        renamed.respell = Some(Respell {
            from: "OLD".into(),
            mode: RespellMode::Exclusive,
        });
        let check = |renamed: Install| {
            authenticate_install_list(Operation::Materialize, &[renamed], canonical.clone())
        };
        check(renamed.clone()).unwrap();
        let mut changed = renamed.clone();
        changed.respell.as_mut().unwrap().from = "unrelated".into();
        assert!(check(changed).is_err());
        renamed.new.as_mut().unwrap().content = ContentId::of(b"different");
        assert!(check(renamed).is_err());
    }

    #[test]
    fn planner_context_indexes_large_structural_delta_by_path_depth() {
        const REPLACEMENTS: usize = 20_000;
        const DEPTH: usize = 2;
        let value = FileValue {
            content: wheat_core::ContentId::of(b"content"),
            kind: FileKind::Regular,
        };
        let mut installs = Vec::with_capacity(REPLACEMENTS * 2);
        for index in 0..REPLACEMENTS {
            installs.push(Install {
                path: format!("root-{index:05}/nested/leaf"),
                old: Some(value),
                new: None,
                observed: None,
                restore_consent: false,
                empty_directory: false,
                staged: String::new(),
                respell: None,
                tombstone: Some(Vec::new()),
            });
        }
        for index in 0..REPLACEMENTS {
            installs.push(Install {
                path: format!("root-{index:05}"),
                old: None,
                new: Some(value),
                observed: None,
                restore_consent: false,
                empty_directory: false,
                staged: String::new(),
                respell: None,
                tombstone: None,
            });
        }

        let mut replacement_lookups = 0_usize;
        let planner = PlannerContext::new_with_replacement_lookup(&installs, |_| {
            replacement_lookups += 1;
        });
        assert_eq!(replacement_lookups, REPLACEMENTS * DEPTH);
        assert_eq!(planner.replaced_directories.len(), REPLACEMENTS);
        for index in 0..REPLACEMENTS {
            let replacement_path = format!("root-{index:05}");
            let replacement = planner
                .replaced_directories
                .get(replacement_path.as_str())
                .unwrap();
            assert_eq!(replacement.first_descendant_operation, index);
            assert_eq!(replacement.expected_leaves.len(), 1);
            let expected_leaf = format!("root-{index:05}/nested/leaf");
            assert!(replacement.expected_leaves.contains(expected_leaf.as_str()));
            assert_eq!(replacement.expected_directories.len(), 1);
            let expected_directory = format!("root-{index:05}/nested");
            assert!(
                replacement
                    .expected_directories
                    .contains(expected_directory.as_str())
            );
        }
    }

    #[test]
    fn planner_context_borrows_deep_prefixes_and_uses_nearest_replacement() {
        const DEPTH: usize = 1_024;
        let value = FileValue {
            content: wheat_core::ContentId::of(b"content"),
            kind: FileKind::Regular,
        };
        let mut leaf = String::from("root");
        let mut nearest_replacement = String::new();
        for depth in 0..DEPTH {
            leaf.push('/');
            leaf.push_str("segment");
            if depth + 1 == DEPTH / 2 {
                nearest_replacement.clone_from(&leaf);
            }
        }
        leaf.push_str("/leaf");
        let installs = vec![
            Install {
                path: leaf,
                old: Some(value),
                new: None,
                observed: None,
                restore_consent: false,
                empty_directory: false,
                staged: String::new(),
                respell: None,
                tombstone: Some(Vec::new()),
            },
            Install {
                path: String::from("root"),
                old: None,
                new: Some(value),
                observed: None,
                restore_consent: false,
                empty_directory: false,
                staged: String::new(),
                respell: None,
                tombstone: None,
            },
            Install {
                path: nearest_replacement.clone(),
                old: None,
                new: Some(value),
                observed: None,
                restore_consent: false,
                empty_directory: false,
                staged: String::new(),
                respell: None,
                tombstone: None,
            },
        ];
        let planner = PlannerContext::new(&installs);

        assert!(!planner.replaced_directories.contains_key("root"));
        let replacement = planner
            .replaced_directories
            .get(nearest_replacement.as_str())
            .unwrap();
        assert_eq!(replacement.expected_leaves.len(), 1);
        assert_eq!(replacement.expected_directories.len(), DEPTH / 2);

        let points_into_install = |path: &str| {
            let pointer = path.as_ptr() as usize;
            installs.iter().any(|install| {
                let start = install.path.as_ptr() as usize;
                let end = start + install.path.len();
                pointer >= start && pointer + path.len() <= end
            })
        };
        assert!(
            planner
                .removed_paths
                .iter()
                .copied()
                .all(points_into_install)
        );
        assert!(
            planner
                .replaced_directories
                .keys()
                .copied()
                .all(points_into_install)
        );
        assert!(
            planner
                .source_directories
                .iter()
                .copied()
                .all(points_into_install)
        );
        assert!(
            planner
                .target_directories
                .iter()
                .copied()
                .all(points_into_install)
        );
        assert!(
            replacement
                .expected_leaves
                .iter()
                .copied()
                .all(points_into_install)
        );
        assert!(
            replacement
                .expected_directories
                .iter()
                .copied()
                .all(points_into_install)
        );
    }

    #[test]
    fn restore_indices_check_only_path_ancestors_at_representative_scale() {
        const LEAVES: usize = 20_000;
        const CHECKS_TO_PINNED_BOUNDARY: usize = 2;
        const FULL_DEPTH: usize = 3;
        let value = FileValue {
            content: wheat_core::ContentId::of(b"content"),
            kind: FileKind::Regular,
        };
        let selectors = (0..LEAVES)
            .map(|index| format!("root-{index:05}/pinned"))
            .collect::<Vec<_>>();
        let selected = (0..LEAVES)
            .map(|index| (format!("root-{index:05}/pinned/nested/leaf"), value))
            .collect::<std::collections::BTreeMap<_, _>>();

        let mut representative_checks = 0_usize;
        let representatives = descendant_representatives(&selectors, &selected, |_| {
            representative_checks += 1;
        });
        assert_eq!(representative_checks, LEAVES * FULL_DEPTH);
        assert_eq!(representatives.len(), LEAVES);

        let obstructions = selectors.iter().map(String::as_str).collect::<HashSet<_>>();
        let mut obstruction_checks = 0_usize;
        for path in selected.keys() {
            assert!(is_shadowed_by_exact_obstruction(
                path,
                &obstructions,
                |_| obstruction_checks += 1,
            ));
        }
        assert_eq!(obstruction_checks, LEAVES * CHECKS_TO_PINNED_BOUNDARY);
    }

    #[test]
    fn staging_a_chunked_file_holds_one_chunk_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let objects = wheat_store::PackedObjectStore::open(root.path().join("storage")).unwrap();
        let content = objects.content_store();
        let length = usize::try_from(wheat_core::CHUNKED_CONTENT_THRESHOLD).unwrap() + 9_000_000;
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let bytes = (0..length)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect::<Vec<_>>();
        let value = FileValue {
            content: content.put(&bytes).unwrap(),
            kind: FileKind::Executable,
        };
        let tx_path = root.path().join("tx");
        fs::create_dir(&tx_path).unwrap();
        let tx = File::open(&tx_path).unwrap();

        TEST_PEAK_READER_HELD_BYTES.store(0, Ordering::Relaxed);
        let leaf = StagedLeaf {
            name: "leaf-00000000",
            kind: value.kind,
            source: LeafSource::Content(value.content),
        };
        write_staged_leaves(&tx, &content, &[leaf]).unwrap();

        let peak = TEST_PEAK_READER_HELD_BYTES.load(Ordering::Relaxed);
        assert!(
            peak > 0 && peak as u64 <= u64::from(wheat_core::MAX_CONTENT_CHUNK_BYTES),
            "staging held {peak} store bytes at once"
        );
        let expected = value_preimage(&content, value).unwrap();
        assert!(authenticate_leaf_at(&tx, "leaf-00000000", &expected).unwrap());
        assert_eq!(fs::read(tx_path.join("leaf-00000000")).unwrap(), bytes);
    }

    #[test]
    fn batches_of_large_files_hold_at_most_the_batch_bound() {
        const FILE_BYTES: usize = 12 * 1024 * 1024;
        const BIG_BYTES: usize = 80 * 1024 * 1024;
        let root = tempfile::tempdir().unwrap();
        let objects = wheat_store::PackedObjectStore::open(root.path().join("storage")).unwrap();
        let content = objects.content_store();
        let repository = LocalRepository {
            counted: None,
            store_id: Uuid::nil(),
            objects,
            content,
            heads: wheat_store::LocalPublicationStore::new(root.path().join("repository.head")),
            frontiers: wheat_store::FrontierIndex::open(&root.path().join("frontiers.sqlite"))
                .unwrap(),
        };
        // Twelve 12 MiB files with one file over the bound in the middle.
        let sizes = (0..12)
            .map(|index| if index == 6 { BIG_BYTES } else { FILE_BYTES })
            .collect::<Vec<_>>();
        let installs = sizes
            .iter()
            .enumerate()
            .map(|(index, &size)| {
                let bytes = vec![u8::try_from(index).unwrap(); size];
                Install {
                    path: format!("data/f{index:02}.bin"),
                    old: None,
                    new: Some(FileValue {
                        content: repository.content.put(&bytes).unwrap(),
                        kind: FileKind::Regular,
                    }),
                    observed: None,
                    restore_consent: false,
                    empty_directory: false,
                    staged: format!("staged-{index:02}"),
                    respell: None,
                    tombstone: None,
                }
            })
            .collect::<Vec<_>>();

        let mut batcher = Batcher {
            repository: &repository,
            installs: &installs,
            next: 0,
            carried: None,
        };
        let mut batches = Vec::new();
        loop {
            let batch = batcher.next_batch().unwrap();
            if batch.is_empty() {
                break;
            }
            let resident = batch
                .iter()
                .map(|loaded| loaded.resident_bytes)
                .sum::<u64>();
            assert!(
                batch.len() == 1 || resident <= MAX_BATCH_RESIDENT_BYTES,
                "a batch of {} installs holds {resident} bytes",
                batch.len()
            );
            batches.push(batch.iter().map(|loaded| loaded.index).collect::<Vec<_>>());
        }
        // Five 12 MiB files fit in 64 MiB. The 80 MiB file is chunked, so staging
        // it holds one chunk, and it shares a batch with five 12 MiB files.
        assert_eq!(
            batches,
            [vec![0, 1, 2, 3, 4], vec![5, 6, 7, 8, 9, 10], vec![11]]
        );
    }

    #[test]
    fn completion_record_is_unique_final_and_follows_all_intents() {
        let root = tempfile::tempdir().unwrap();
        let tx = open_directory(root.path()).unwrap();
        let id = Uuid::now_v7();
        let mut progress = create_progress(&tx).unwrap();
        append_install_intents(&mut progress, id, 1).unwrap();
        append_completion(&mut progress, id, 2).unwrap();
        assert_eq!(
            read_progress(&mut progress, id, 2).unwrap(),
            ProgressState {
                intents: 1,
                batch_start: 0,
                complete: false,
                aborted: false
            }
        );

        progress.set_len(PROGRESS_RECORD_BYTES as u64).unwrap();
        progress.seek(SeekFrom::End(0)).unwrap();
        append_install_intents(&mut progress, id, 2).unwrap();
        append_completion(&mut progress, id, 2).unwrap();
        let complete = ProgressState {
            intents: 2,
            batch_start: 1,
            complete: true,
            aborted: false,
        };
        assert_eq!(read_progress(&mut progress, id, 2).unwrap(), complete);
        append_completion(&mut progress, id, 2).unwrap();
        assert_eq!(read_progress(&mut progress, id, 2).unwrap(), complete);
        assert_eq!(
            progress.metadata().unwrap().len(),
            u64::try_from(3 * PROGRESS_RECORD_BYTES).unwrap()
        );
    }

    #[test]
    fn a_batch_record_must_move_forward_by_at_most_one_batch() {
        let root = tempfile::tempdir().unwrap();
        let tx = open_directory(root.path()).unwrap();
        let id = Uuid::now_v7();
        let installs = 3 * MAX_BATCH_INSTALLS;
        for ends in [
            [MAX_BATCH_INSTALLS, MAX_BATCH_INSTALLS],
            [MAX_BATCH_INSTALLS, MAX_BATCH_INSTALLS - 1],
            [MAX_BATCH_INSTALLS, 2 * MAX_BATCH_INSTALLS + 1],
            [MAX_BATCH_INSTALLS, installs + 1],
        ] {
            let mut progress = create_progress(&tx).unwrap();
            for end in ends {
                append_install_intents(&mut progress, id, end).unwrap();
            }
            // A bad final record reads as torn, so add a valid one after it.
            append_completion(&mut progress, id, installs).unwrap();
            assert!(
                read_progress(&mut progress, id, installs).is_err(),
                "{ends:?}"
            );
            drop(progress);
            fs::remove_file(root.path().join(PROGRESS_NAME)).unwrap();
        }
        let mut progress = create_progress(&tx).unwrap();
        append_install_intents(&mut progress, id, MAX_BATCH_INSTALLS + 1).unwrap();
        append_completion(&mut progress, id, installs).unwrap();
        assert!(read_progress(&mut progress, id, installs).is_err());
    }

    #[test]
    fn path_ancestors_lists_proper_ancestors_nearest_first() {
        assert_eq!(path_ancestors("a/b/c").collect::<Vec<_>>(), ["a/b", "a"]);
        assert_eq!(path_ancestors("a").count(), 0);
    }

    #[test]
    fn bounded_journal_writer_refuses_growth_past_limit() {
        let mut writer = BoundedJournalWriter { bytes: Vec::new() };
        writer.bytes.resize(MAX_JOURNAL_BYTES - 2, 0);
        assert_eq!(writer.write(&[1]).unwrap(), 1);
        let error = writer.write(&[2]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(writer.bytes.len(), MAX_JOURNAL_BYTES - 1);
    }

    #[test]
    fn selector_validation_rejects_noncanonical_and_oversized_inputs() {
        assert!(validate_selectors(&[]).is_err());
        assert!(validate_selectors(&[String::from("b"), String::from("a")]).is_err());
        assert!(validate_selectors(&[String::from("a"), String::from("a")]).is_err());
        assert!(validate_selectors(&["x".repeat(MAX_PATH_BYTES + 1)]).is_err());
        validate_selectors(&[String::from("a"), String::from("a/b"), String::from("b")]).unwrap();
    }

    #[test]
    fn progress_log_rejects_corrupt_interior_records() {
        let root = tempfile::tempdir().unwrap();
        let tx = open_directory(root.path()).unwrap();
        let id = Uuid::now_v7();
        let mut progress = create_progress(&tx).unwrap();
        for end in 1..=3 {
            append_install_intents(&mut progress, id, end).unwrap();
        }
        drop(progress);
        let path = root.path().join(PROGRESS_NAME);
        let mut corruptor = fs::OpenOptions::new().write(true).open(&path).unwrap();
        corruptor.seek(SeekFrom::Start(8)).unwrap();
        corruptor.write_all(&[0]).unwrap();
        corruptor.sync_data().unwrap();
        drop(corruptor);
        let mut progress = open_progress(&tx).unwrap();

        assert!(read_progress(&mut progress, id, 3).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn no_replace_rename_preserves_a_concurrent_destination() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("source"), b"source").unwrap();
        fs::write(root.path().join("destination"), b"external").unwrap();
        let directory = open_directory(root.path()).unwrap();
        assert!(rename_noreplace(&directory, "source", &directory, "destination").is_err());
        assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
        assert_eq!(
            fs::read(root.path().join("destination")).unwrap(),
            b"external"
        );
    }
}
