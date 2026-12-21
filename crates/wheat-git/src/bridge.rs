//! Orchestration for preparing and publishing a Wheat Git projection.

use std::{
    fs::File,
    path::{Path, PathBuf},
};

use thiserror::Error;
use wheat_core::{ChangeMapId, LabelAnnotation, ProjectedCommitSetId, ViewId};
use wheat_store::{ContentStore, ImmutableObjectStore, open_private_lock_file};

use crate::{
    export::{
        ExportAnchor, ExportError, ExportOptions, ExportResult, export_revision_history, write_tag,
    },
    push::{
        PushError, PushMode, PushReport, RemoteOid, RemoteState, cache_observed_ref,
        count_commits_not_in, fetch_remote_heads, is_ancestor, observe_remote_ref,
        observe_remote_tag, push_ref, push_tag, remote_heads_contain,
    },
};

pub const PROJECTION_REF: &str = "refs/wheat/push";
/// Local refs naming prepared tag objects, one per tag name.
pub const TAG_SOURCE_PREFIX: &str = "refs/wheat/tags/";

/// An annotated tag ready to create on a remote, or already there.
#[derive(Debug)]
pub struct PreparedTagPush {
    pub projection_path: PathBuf,
    pub source_ref: String,
    /// Full remote ref, `refs/tags/<name>`.
    pub tag_ref: String,
    pub tag_object: gix::ObjectId,
    pub commit: gix::ObjectId,
    /// The remote already has exactly this tag object.
    pub up_to_date: bool,
    /// The remote tag object this push replaces, when the label moved and the caller
    /// allowed replacing it.
    pub replaces: Option<RemoteOid>,
    remote_url: String,
    _lock: ProjectionLock,
}

#[derive(Debug)]
pub struct PreparedPush {
    pub projection_path: PathBuf,
    pub source_ref: &'static str,
    pub destination_ref: String,
    pub remote_state: RemoteState,
    pub export: ExportResult,
    /// The commits the push gives the remote: those of the projection it doesn't have.
    pub new_commits: usize,
    remote_url: String,
    pub force_with_lease: bool,
    _lock: ProjectionLock,
}

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("Git projection failed")]
    Export(#[from] ExportError),
    #[error("Git transport preparation failed")]
    Push(#[from] PushError),
    #[error("cannot initialize Git projection at {path}: {message}")]
    Initialize { path: PathBuf, message: String },
    #[error("cannot lock Git projection at {path}: {message}")]
    Lock { path: PathBuf, message: String },
    #[error(
        "remote {destination} points at unknown commit {oid}; refusing to rewrite it. If \
         others pushed to it, `wheat pull` brings their commits in first"
    )]
    UnknownRemoteTip { destination: String, oid: String },
    #[error("selected Wheat view has no revision applications to project")]
    EmptyProjection,
    #[error("prepared Git push was rejected: {0}")]
    Rejected(String),
    #[error(
        "tag {tag} would point at commit {commit}, which is on no branch of the remote; push the branch first"
    )]
    TagCommitNotOnRemoteBranch { tag: String, commit: String },
    #[error(
        "remote already has {tag} as tag object {remote}, not {local}; pass --force-with-lease \
         to replace it"
    )]
    TagExists {
        tag: String,
        remote: String,
        local: String,
    },
}

/// Prepare a deterministic Git projection without changing the remote.
///
/// `changes` and `projected_commits` are the pinned repository state's logical-change
/// map, from which each commit's message is built, and its projected commits, which
/// recognise a remote tip this or another store pushed. The caller records the
/// commits of [`ExportResult::projected`] before publishing them.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(level = "debug", skip_all)]
pub async fn prepare_push<O: ImmutableObjectStore>(
    objects: &O,
    content: &ContentStore,
    selected: ViewId,
    base: ViewId,
    changes: ChangeMapId,
    projected_commits: ProjectedCommitSetId,
    projection_path: &Path,
    remote_url: &str,
    destination: &str,
    force_with_lease: bool,
) -> Result<PreparedPush, BridgeError> {
    let lock = ProjectionLock::acquire(projection_path)?;
    let remote_state = observe_remote_ref(remote_url, destination)?;
    let git = open_or_initialize_bare(projection_path)?;
    cache_observed_ref(projection_path, remote_url, destination, &remote_state)?;

    let mut options = ExportOptions {
        projected_commits: Some(projected_commits),
        ..ExportOptions::default()
    };
    if let RemoteState::Present(oid) = &remote_state {
        options.anchor = ExportAnchor::Commit(oid.object_id()?);
    }

    let (export, new_commits) =
        match export_revision_history(objects, content, selected, base, changes, &git, &options)
            .await
        {
            // Everything after the anchor, the remote's tip, is new to it; with no
            // remote branch, everything is.
            Ok(export) => {
                let new_commits = export
                    .projected
                    .iter()
                    .filter(|application| !application.reused_anchor)
                    .count();
                (export, new_commits)
            }
            Err(ExportError::UnmatchedAnchor(_)) | Err(ExportError::MissingAnchor(_)) => {
                options.anchor = ExportAnchor::None;
                let complete = export_revision_history(
                    objects, content, selected, base, changes, &git, &options,
                )
                .await?;
                let tip = complete.tip.ok_or(BridgeError::EmptyProjection)?;
                let RemoteState::Present(oid) = &remote_state else {
                    unreachable!("an unmatched anchor requires a present remote ref")
                };
                if !force_with_lease && !is_ancestor(projection_path, oid, tip)? {
                    return Err(BridgeError::UnknownRemoteTip {
                        destination: destination.into(),
                        oid: oid.as_str().into(),
                    });
                }
                // The whole chain was projected again, but the remote may already have
                // much of it: imported commits, and native ones below a rewrite.
                let new_commits = count_commits_not_in(projection_path, tip, oid)?;
                (complete, new_commits)
            }
            Err(error) => return Err(error.into()),
        };
    let tip = export.tip.ok_or(BridgeError::EmptyProjection)?;
    git.reference(
        PROJECTION_REF,
        tip,
        gix::refs::transaction::PreviousValue::Any,
        "prepare Wheat Git projection",
    )
    .map_err(|error| BridgeError::Initialize {
        path: projection_path.into(),
        message: error.to_string(),
    })?;

    Ok(PreparedPush {
        projection_path: projection_path.into(),
        source_ref: PROJECTION_REF,
        destination_ref: destination.into(),
        remote_state,
        export,
        new_commits,
        remote_url: remote_url.into(),
        force_with_lease,
        _lock: lock,
    })
}

/// Prepare annotated tag `name` for `selected` without changing the remote.
///
/// The commit comes from one fixed rule, [`ExportAnchor::NewestImported`], so it
/// depends only on the view, and the tag object only on that commit, the name and the
/// stored `annotation`: the same label gives the same object IDs on any machine, any
/// time. The tag is refused unless its commit is already reachable from a branch on
/// the remote, which catches any drift between this rule and how the branch was
/// pushed. An existing remote tag is accepted if it is this exact tag object, and
/// replaced (under a lease on what was observed) only with `force_with_lease`: a moved
/// annotated label makes a different tag object.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_tag_push<O: ImmutableObjectStore>(
    objects: &O,
    content: &ContentStore,
    selected: ViewId,
    base: ViewId,
    changes: ChangeMapId,
    annotation: &LabelAnnotation,
    projection_path: &Path,
    remote_url: &str,
    name: &str,
    force_with_lease: bool,
) -> Result<PreparedTagPush, BridgeError> {
    let tag_ref = format!("refs/tags/{name}");
    let lock = ProjectionLock::acquire(projection_path)?;
    let remote_state = observe_remote_tag(remote_url, &tag_ref)?;
    let git = open_or_initialize_bare(projection_path)?;
    fetch_remote_heads(projection_path, remote_url)?;

    let options = ExportOptions {
        anchor: ExportAnchor::NewestImported,
        ..ExportOptions::default()
    };
    let not_on_branch = |commit: gix::ObjectId| BridgeError::TagCommitNotOnRemoteBranch {
        tag: tag_ref.clone(),
        commit: commit.to_string(),
    };
    let export =
        match export_revision_history(objects, content, selected, base, changes, &git, &options)
            .await
        {
            Ok(export) => export,
            // The imported commit is on no fetched branch, or it would be here.
            Err(ExportError::MissingAnchor(commit)) => return Err(not_on_branch(commit)),
            Err(error) => return Err(error.into()),
        };
    let commit = export.tip.ok_or(BridgeError::EmptyProjection)?;
    if !remote_heads_contain(projection_path, commit)? {
        return Err(not_on_branch(commit));
    }
    let tag_object = write_tag(&git, commit, name, annotation)?;
    let (up_to_date, replaces) = match remote_state {
        RemoteState::Absent => (false, None),
        RemoteState::Present(remote) if remote.object_id()? == tag_object => (true, None),
        RemoteState::Present(remote) if force_with_lease => (false, Some(remote)),
        RemoteState::Present(remote) => {
            return Err(BridgeError::TagExists {
                tag: tag_ref,
                remote: remote.as_str().into(),
                local: tag_object.to_string(),
            });
        }
    };
    let source_ref = format!("{TAG_SOURCE_PREFIX}{name}");
    git.reference(
        source_ref.as_str(),
        tag_object,
        gix::refs::transaction::PreviousValue::Any,
        "prepare Wheat Git tag",
    )
    .map_err(|error| BridgeError::Initialize {
        path: projection_path.into(),
        message: error.to_string(),
    })?;

    Ok(PreparedTagPush {
        projection_path: projection_path.into(),
        source_ref,
        tag_ref,
        tag_object,
        commit,
        up_to_date,
        replaces,
        remote_url: remote_url.into(),
        _lock: lock,
    })
}

/// Create a prepared tag on the remote. Returns `None` when it was already there.
pub fn publish_tag(prepared: PreparedTagPush) -> Result<Option<PushReport>, BridgeError> {
    if prepared.up_to_date {
        return Ok(None);
    }
    let report = push_tag(
        &prepared.projection_path,
        &prepared.remote_url,
        &prepared.source_ref,
        &prepared.tag_ref,
        prepared.replaces.as_ref(),
    )?;
    if !report.accepted() {
        let detail = report.stderr.to_string_lossy();
        return Err(BridgeError::Rejected(if detail.is_empty() {
            "git did not accept the tag".into()
        } else {
            detail
        }));
    }
    Ok(Some(report))
}

/// Publish an already-prepared projection to its explicitly selected destination.
pub fn publish_prepared(prepared: PreparedPush) -> Result<PushReport, BridgeError> {
    let mode = match (&prepared.remote_state, prepared.force_with_lease) {
        (RemoteState::Present(oid), true) => PushMode::ForceWithLease(oid.clone()),
        (RemoteState::Absent, true) => PushMode::ForceWithLeaseAbsent,
        _ => PushMode::Normal,
    };
    let report = push_ref(
        &prepared.projection_path,
        &prepared.remote_url,
        prepared.source_ref,
        &prepared.destination_ref,
        mode,
    )?;
    if !report.accepted() {
        let detail = report.stderr.to_string_lossy();
        return Err(BridgeError::Rejected(if detail.is_empty() {
            "git did not accept the destination update".into()
        } else {
            detail
        }));
    }
    Ok(report)
}

#[derive(Debug)]
pub(crate) struct ProjectionLock {
    file: File,
}

impl ProjectionLock {
    pub(crate) fn acquire(projection: &Path) -> Result<Self, BridgeError> {
        let file_name = projection.file_name().ok_or_else(|| BridgeError::Lock {
            path: projection.into(),
            message: "projection path has no file name".into(),
        })?;
        let mut lock_name = file_name.to_os_string();
        lock_name.push(".lock");
        let lock_path = projection.with_file_name(&lock_name);
        let parent = lock_path.parent().unwrap_or_else(|| Path::new("."));
        let file =
            open_private_lock_file(parent, &lock_name).map_err(|error| BridgeError::Lock {
                path: lock_path.clone(),
                message: error.to_string(),
            })?;
        if let Err(error) = file.try_lock() {
            let message = match error {
                std::fs::TryLockError::WouldBlock => {
                    "another Wheat Git projection is already in progress".into()
                }
                std::fs::TryLockError::Error(error) => error.to_string(),
            };
            return Err(BridgeError::Lock {
                path: lock_path,
                message,
            });
        }
        Ok(Self { file })
    }
}

impl Drop for ProjectionLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub(crate) fn open_or_initialize_bare(path: &Path) -> Result<gix::Repository, BridgeError> {
    if path.exists() {
        return gix::open(path).map_err(|error| BridgeError::Initialize {
            path: path.into(),
            message: error.to_string(),
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| BridgeError::Initialize {
            path: path.into(),
            message: error.to_string(),
        })?;
    }
    gix::init_bare(path).map_err(|error| BridgeError::Initialize {
        path: path.into(),
        message: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::{BridgeError, ProjectionLock};

    #[test]
    fn lock_names_preserve_the_complete_projection_name() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("projection");
        let dotted = directory.path().join("projection.git");
        let _plain_lock = ProjectionLock::acquire(&plain).unwrap();
        let _dotted_lock = ProjectionLock::acquire(&dotted).unwrap();
        assert!(directory.path().join("projection.lock").is_file());
        assert!(directory.path().join("projection.git.lock").is_file());
    }

    #[test]
    fn lock_is_exclusive_and_does_not_truncate_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let projection = directory.path().join("projection.git");
        let lock_path = directory.path().join("projection.git.lock");
        let contents = b"existing lock contents";
        std::fs::write(&lock_path, contents).unwrap();

        let first = ProjectionLock::acquire(&projection).unwrap();
        assert!(matches!(
            ProjectionLock::acquire(&projection),
            Err(BridgeError::Lock { path, message })
                if path == lock_path && message == "another Wheat Git projection is already in progress"
        ));
        drop(first);
        drop(ProjectionLock::acquire(&projection).unwrap());
        assert_eq!(std::fs::read(&lock_path).unwrap(), contents);
    }

    #[test]
    fn lock_provisions_missing_parent_directories() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("missing/nested");
        let projection = parent.join("projection.git");
        let _lock = ProjectionLock::acquire(&projection).unwrap();
        assert!(parent.join("projection.git.lock").is_file());
    }

    #[test]
    fn lock_rejects_a_directory_leaf_and_leaves_it_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let projection = directory.path().join("projection.git");
        let lock_path = directory.path().join("projection.git.lock");
        std::fs::create_dir(&lock_path).unwrap();
        let marker = lock_path.join("keep");
        std::fs::write(&marker, b"untouched").unwrap();

        assert!(matches!(
            ProjectionLock::acquire(&projection),
            Err(BridgeError::Lock { path, .. }) if path == lock_path
        ));
        assert!(lock_path.is_dir());
        assert_eq!(std::fs::read(&marker).unwrap(), b"untouched");
    }
}
