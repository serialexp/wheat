//! Orchestration for preparing and publishing a Wheat Git projection.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use thiserror::Error;
use wheat_core::{ChangeMapId, LabelAnnotation, ProjectedCommitSetId, ViewId};
use wheat_store::{ContentStore, ImmutableObjectStore, PrivateDirectory};

use crate::{
    export::{ExportAnchor, ExportError, ExportOptions, ExportResult, export_held, write_tag_held},
    push::{
        Projection, PushError, PushMode, PushReport, RemoteOid, RemoteState, cache_observed_ref,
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
    held: PrivateDirectory,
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
    held: PrivateDirectory,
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
    let (git, held) = lock.open_or_initialize_bare(projection_path)?;
    verify_projection(projection_path, &held)?;
    cache_observed_ref(
        Projection::new(projection_path, &held),
        remote_url,
        destination,
        &remote_state,
    )?;

    let mut options = ExportOptions {
        projected_commits: Some(projected_commits),
        ..ExportOptions::default()
    };
    if let RemoteState::Present(oid) = &remote_state {
        options.anchor = ExportAnchor::Commit(oid.object_id()?);
    }

    let (export, new_commits) = match export_held(
        objects, content, selected, base, changes, &git, &options, &held,
    )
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
            let complete = export_held(
                objects, content, selected, base, changes, &git, &options, &held,
            )
            .await?;
            let tip = complete.tip.ok_or(BridgeError::EmptyProjection)?;
            let RemoteState::Present(oid) = &remote_state else {
                unreachable!("an unmatched anchor requires a present remote ref")
            };
            verify_projection(projection_path, &held)?;
            if !force_with_lease && !is_ancestor(Projection::new(projection_path, &held), oid, tip)?
            {
                return Err(BridgeError::UnknownRemoteTip {
                    destination: destination.into(),
                    oid: oid.as_str().into(),
                });
            }
            // The whole chain was projected again, but the remote may already have
            // much of it: imported commits, and native ones below a rewrite.
            verify_projection(projection_path, &held)?;
            let new_commits =
                count_commits_not_in(Projection::new(projection_path, &held), tip, oid)?;
            (complete, new_commits)
        }
        Err(error) => return Err(error.into()),
    };
    let tip = export.tip.ok_or(BridgeError::EmptyProjection)?;
    write_source_ref(&held, PROJECTION_REF, tip)
        .map_err(|error| initialization_error(projection_path, error))?;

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
        held,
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
    let (git, held) = lock.open_or_initialize_bare(projection_path)?;
    verify_projection(projection_path, &held)?;
    fetch_remote_heads(Projection::new(projection_path, &held), remote_url)?;

    let options = ExportOptions {
        anchor: ExportAnchor::NewestImported,
        ..ExportOptions::default()
    };
    let not_on_branch = |commit: gix::ObjectId| BridgeError::TagCommitNotOnRemoteBranch {
        tag: tag_ref.clone(),
        commit: commit.to_string(),
    };
    let export = match export_held(
        objects, content, selected, base, changes, &git, &options, &held,
    )
    .await
    {
        Ok(export) => export,
        // The imported commit is on no fetched branch, or it would be here.
        Err(ExportError::MissingAnchor(commit)) => return Err(not_on_branch(commit)),
        Err(error) => return Err(error.into()),
    };
    let commit = export.tip.ok_or(BridgeError::EmptyProjection)?;
    verify_projection(projection_path, &held)?;
    if !remote_heads_contain(Projection::new(projection_path, &held), commit)? {
        return Err(not_on_branch(commit));
    }
    let tag_object = write_tag_held(&git, commit, name, annotation, &held)?;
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
    write_source_ref(&held, &source_ref, tag_object)
        .map_err(|error| initialization_error(projection_path, error))?;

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
        held,
    })
}

/// Create a prepared tag on the remote. Returns `None` when it was already there.
pub fn publish_tag(prepared: PreparedTagPush) -> Result<Option<PushReport>, BridgeError> {
    if prepared.up_to_date {
        return Ok(None);
    }
    verify_projection(&prepared.projection_path, &prepared.held)?;
    let report = push_tag(
        Projection::new(&prepared.projection_path, &prepared.held),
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
    verify_projection(&prepared.projection_path, &prepared.held)?;
    let report = push_ref(
        Projection::new(&prepared.projection_path, &prepared.held),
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
    parent: PrivateDirectory,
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
        let parent_path = lock_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let lock_error = |error: io::Error| BridgeError::Lock {
            path: lock_path.clone(),
            message: error.to_string(),
        };
        let parent = PrivateDirectory::open(parent_path, true).map_err(lock_error)?;
        let file = parent.lock_file(&lock_name).map_err(lock_error)?;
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
        Ok(Self { file, parent })
    }

    pub(crate) fn open_or_initialize_bare(
        &self,
        path: &Path,
    ) -> Result<(gix::Repository, PrivateDirectory), BridgeError> {
        let name = path.file_name().expect("locked projection has a name");
        let held = match self.parent.open_child(name) {
            Ok(held) => Ok(held),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                initialize_bare(&self.parent, name)
            }
            Err(error) => Err(error),
        }
        .map_err(|error| initialization_error(path, error))?;
        let git = open_bare(path, &held)?;
        Ok((git, held))
    }
}

impl Drop for ProjectionLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub(crate) fn open_bare(
    path: &Path,
    held: &PrivateDirectory,
) -> Result<gix::Repository, BridgeError> {
    verify_projection(path, held)?;
    let git = gix::open(path).map_err(|error| initialization_error(path, error))?;
    if !git.is_bare() {
        return Err(initialization_error(
            path,
            "projection is not a bare repository",
        ));
    }
    verify_projection(path, held)?;
    Ok(git)
}

pub(crate) fn verify_projection(path: &Path, held: &PrivateDirectory) -> Result<(), BridgeError> {
    held.verify_path(path)
        .map_err(|error| initialization_error(path, error))
}

fn initialization_error(path: &Path, error: impl std::fmt::Display) -> BridgeError {
    BridgeError::Initialize {
        path: path.into(),
        message: error.to_string(),
    }
}

/// These refs are private scratch inputs to Git push, not user refs. The
/// sibling lock serializes all Wheat updates; Git's conventional exclusive
/// ref lock also prevents overwriting an existing lock owned by another writer.
fn write_source_ref(held: &PrivateDirectory, name: &str, oid: gix::ObjectId) -> io::Result<()> {
    use gix::bstr::ByteSlice as _;
    gix::validate::reference::name_partial(name.as_bytes().as_bstr())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let (parents, leaf) = name.rsplit_once('/').expect("source ref has a parent");
    let mut directories = parents.split('/');
    let mut parent = held.open_child(OsStr::new(directories.next().expect("refs")))?;
    for component in directories {
        parent = parent.provision_child(OsStr::new(component), false)?;
    }
    let leaf = OsStr::new(leaf);
    let mut lock = leaf.to_os_string();
    lock.push(".lock");
    let mut file = parent.create_file(&lock)?;
    let result = writeln!(file, "{oid}");
    drop(file);
    let result = result.and_then(|()| parent.replace(&lock, leaf));
    if result.is_err() {
        let _ = parent.unlink(&lock);
    }
    result
}

fn initialize_bare(parent: &PrivateDirectory, name: &OsStr) -> io::Result<PrivateDirectory> {
    let temporary = format!(".git-projection-{}.tmp", uuid::Uuid::now_v7());
    let temporary = OsStr::new(&temporary);
    let stage = parent.create_directory(temporary)?;
    let result = (|| {
        let objects = stage.provision_child(OsStr::new("objects"), false)?;
        objects.provision_child(OsStr::new("pack"), false)?;
        objects.provision_child(OsStr::new("info"), false)?;
        let refs = stage.provision_child(OsStr::new("refs"), false)?;
        refs.provision_child(OsStr::new("heads"), false)?;
        refs.provision_child(OsStr::new("tags"), false)?;
        stage
            .create_file(OsStr::new("HEAD"))?
            .write_all(b"ref: refs/heads/main\n")?;
        stage
            .create_file(OsStr::new("config"))?
            .write_all(b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n")?;
        parent.install_directory(temporary, name)
    })();
    match result {
        Ok(()) => Ok(stage),
        Err(error) => match parent.remove_directory(temporary, &stage) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(io::Error::new(
                error.kind(),
                format!("{error}; could not clean projection stage: {cleanup}"),
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{BridgeError, ProjectionLock};

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn projection_initialization_rejects_a_symlink_to_an_existing_repository() {
        let scratch = tempfile::tempdir().unwrap();
        let outside = scratch.path().join("outside.git");
        gix::init_bare(&outside).unwrap();
        let projection = scratch.path().join("projection.git");
        std::os::unix::fs::symlink(&outside, &projection).unwrap();
        let lock = ProjectionLock::acquire(&projection).unwrap();
        assert!(lock.open_or_initialize_bare(&projection).is_err());
        assert!(projection.is_symlink());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn initialized_projection_is_bare_and_handoff_rejects_a_replacement() {
        let scratch = tempfile::tempdir().unwrap();
        let projection = scratch.path().join("projection.git");
        let lock = ProjectionLock::acquire(&projection).unwrap();
        let (git, held) = lock.open_or_initialize_bare(&projection).unwrap();
        assert!(git.is_bare());
        assert!(projection.join("objects/pack").is_dir());
        let moved = scratch.path().join("original.git");
        std::fs::rename(&projection, &moved).unwrap();
        gix::init_bare(&projection).unwrap();
        assert!(super::verify_projection(&projection, &held).is_err());
        assert!(super::verify_projection(&moved, &held).is_ok());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn source_refs_are_published_through_the_held_projection() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("projection.git");
        let lock = ProjectionLock::acquire(&path).unwrap();
        let (_, held) = lock.open_or_initialize_bare(&path).unwrap();
        let moved = scratch.path().join("held.git");
        std::fs::rename(&path, &moved).unwrap();
        gix::init_bare(&path).unwrap();
        let name = "refs/wheat/tags/team/release";
        let id = gix::ObjectId::from_hex(b"1234567890123456789012345678901234567890").unwrap();
        super::write_source_ref(&held, name, id).unwrap();
        assert_eq!(
            std::fs::read_to_string(moved.join(name)).unwrap(),
            format!("{id}\n")
        );
        assert!(!path.join(name).exists());
        let lock_leaf = moved.join(format!("{name}.lock"));
        std::fs::write(&lock_leaf, b"another writer").unwrap();
        assert!(super::write_source_ref(&held, name, id).is_err());
        assert_eq!(std::fs::read(&lock_leaf).unwrap(), b"another writer");
        assert!(super::write_source_ref(&held, "refs/wheat/tags/../escape", id).is_err());
    }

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
