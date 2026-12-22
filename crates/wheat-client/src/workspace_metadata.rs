use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;
use wheat_core::{
    ChangeId, MaterializedRootsRecord, PendingRepositoryCasRecord,
    PendingRepositoryOperationRecord, RepositoryEnvelopeId, RepositoryRootRecord,
    StoreMetadataRecord, TreeId, ViewId, WorkspaceMetadataRecord, decode_store_metadata,
    decode_workspace_metadata, encode_store_metadata, encode_workspace_metadata,
};
use wheat_store::{PublicationBarrier, RepositoryHead};

use crate::sys::{self, Creation, EntryKind, OpenFile, Rename};

const CONTROL_DIR: &str = ".wheat";

/// A store's identity, in its root.
pub const STORE_METADATA_FILE: &str = "store.meta";
/// A workspace's metadata, in its `.wheat` directory.
pub const WORKSPACE_METADATA_FILE: &str = "workspace.meta";
/// Where a workspace made with `--store-in-workspace` keeps its store, in its `.wheat`
/// directory, which workspace scans leave out.
pub const WORKSPACE_STORE_DIR: &str = "store";
/// The most bytes a store or workspace metadata file may hold.
const MAX_METADATA_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreMetadata {
    pub store_id: Uuid,
}

/// A workspace's binding to its store and label, kept in `.wheat/workspace.meta`.
/// Serde serves only the rewrite transaction journal, which holds a workspace's old
/// and new metadata while a rewrite is in flight.
///
/// A workspace made for one view (`wheat switch --view`, `wheat clone --view`) follows
/// no label: `active_label` is `None`, and its basis is that view, which
/// `observed_label_binding` repeats. Commands that read the label refuse there until
/// the workspace switches to one ([`WorkspaceMetadata::followed_label`]).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMetadata {
    pub workspace_id: Uuid,
    pub registration_token: Uuid,
    pub store: WorkspaceStore,
    pub active_label: Option<String>,
    pub basis: ViewId,
    pub observed_label_binding: ViewId,
    pub selected_frontier: Option<ViewId>,
    pub materialized: Option<MaterializedState>,
    pub selected_change: Option<ChangeId>,
    pub pending_repository_operation: Option<PendingRepositoryOperation>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingRepositoryOperation {
    pub expected_head: SerializedHead,
    pub proposed_head: SerializedHead,
    pub resulting_frontier: ViewId,
    pub selected_change: Option<ChangeId>,
    /// The operation moves the workspace's label to `resulting_frontier`, so the
    /// workspace rebinds there: basis and observed binding become that view and it
    /// selects no frontier.
    pub rebinds: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceStore {
    pub path: PathBuf,
    pub store_id: Uuid,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterializedState {
    pub repository_head: SerializedHead,
    pub view: ViewId,
    pub tree: TreeId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerializedHead {
    pub generation: u64,
    pub envelope: RepositoryEnvelopeId,
}

pub struct PreparedWorkspaceMetadata(PreparedMetadata);

/// A synced temporary metadata file and its destination in one held directory.
pub(crate) struct PreparedMetadata {
    directory: File,
    destination: &'static str,
    temporary: Option<TemporaryMetadata>,
}

struct TemporaryMetadata {
    name: String,
    file: File,
}

#[derive(Debug, Error)]
pub enum WorkspaceMetadataPublishError {
    #[error("metadata was not published")]
    BeforePublish(#[source] io::Error),
    #[error("metadata was published but its durability barrier failed")]
    PublishedButUnsynced(#[source] io::Error),
}

impl From<RepositoryHead> for SerializedHead {
    fn from(head: RepositoryHead) -> Self {
        Self {
            generation: head.generation,
            envelope: head.envelope,
        }
    }
}

impl From<SerializedHead> for RepositoryHead {
    fn from(head: SerializedHead) -> Self {
        Self {
            generation: head.generation,
            envelope: head.envelope,
        }
    }
}

impl From<SerializedHead> for RepositoryRootRecord {
    fn from(head: SerializedHead) -> Self {
        Self {
            generation: head.generation,
            envelope: head.envelope,
        }
    }
}

impl From<RepositoryRootRecord> for SerializedHead {
    fn from(head: RepositoryRootRecord) -> Self {
        Self {
            generation: head.generation,
            envelope: head.envelope,
        }
    }
}

impl From<&MaterializedState> for MaterializedRootsRecord {
    fn from(state: &MaterializedState) -> Self {
        Self {
            repository_head: state.repository_head.into(),
            view: state.view,
            tree: state.tree,
        }
    }
}

impl From<MaterializedRootsRecord> for MaterializedState {
    fn from(record: MaterializedRootsRecord) -> Self {
        Self {
            repository_head: record.repository_head.into(),
            view: record.view,
            tree: record.tree,
        }
    }
}

impl StoreMetadata {
    pub fn create(root: &Path) -> Result<Self> {
        let directory = sys::open_directory(root)
            .with_context(|| format!("open Wheat store {}", root.display()))?;
        Self::create_in(&directory, None)
            .with_context(|| format!("create {} in {}", STORE_METADATA_FILE, root.display()))
    }

    pub(crate) fn create_in(directory: &File, enclosing_parent: Option<&File>) -> Result<Self> {
        let metadata = Self {
            store_id: Uuid::now_v7(),
        };
        let bytes = encode_store_metadata(StoreMetadataRecord {
            store_id: metadata.store_id,
        })?;
        // Do not expose an empty, partial, or unsynced identity under the
        // final name. A previous publisher's identity is never replaced.
        PreparedMetadata::new_with_mode(
            directory.try_clone()?,
            STORE_METADATA_FILE,
            &bytes,
            0o666,
        )?
        .publish_with_parent(
            Rename::NoReplace,
            "client.store-metadata.create",
            enclosing_parent,
        )?;
        Ok(metadata)
    }

    pub fn read(root: &Path) -> Result<Self> {
        let path = root.join(STORE_METADATA_FILE);
        let record = decode_store_metadata(&read_bounded(&path)?)
            .with_context(|| format!("unsupported Wheat store metadata at {}", path.display()))?;
        Ok(Self {
            store_id: record.store_id,
        })
    }

    /// A new workspace will persist this identity, unlike discovery/inspection.
    pub(crate) fn adopt_for_workspace(root: &Path) -> Result<Self> {
        let directory = sys::open_directory(root)?;
        let file = open_regular_metadata(&directory, STORE_METADATA_FILE)?;
        let path = root.join(STORE_METADATA_FILE);
        let record = decode_store_metadata(&read_metadata_bytes(&file, &path)?)
            .with_context(|| format!("unsupported Wheat store metadata at {}", path.display()))?;
        let barrier = PublicationBarrier::new("client.store-metadata.adopt", &file)?;
        barrier.sync_held_ancestors(&directory)?;
        barrier.finish()?.acknowledge();
        sys::verified_path::verify_directory(&directory, root)?;
        let installed = open_regular_metadata(&directory, STORE_METADATA_FILE)?;
        ensure!(
            sys::same_file_handles(&installed, &file)?,
            "store metadata changed during adoption"
        );
        Ok(Self {
            store_id: record.store_id,
        })
    }
}

impl WorkspaceMetadata {
    /// A workspace on `active_label` at `basis`, pinning `selected_frontier` when the
    /// label had one frontier to select, or on `basis` alone when it follows no label.
    /// Materializing reads only what is pinned here.
    pub fn new(
        store_path: PathBuf,
        store_id: Uuid,
        active_label: Option<String>,
        basis: ViewId,
        selected_frontier: Option<ViewId>,
    ) -> Self {
        Self {
            workspace_id: Uuid::now_v7(),
            registration_token: Uuid::now_v7(),
            store: WorkspaceStore {
                path: store_path,
                store_id,
            },
            active_label,
            basis,
            observed_label_binding: basis,
            selected_frontier,
            materialized: None,
            selected_change: None,
            pending_repository_operation: None,
        }
    }

    pub fn effective_view(&self) -> ViewId {
        self.selected_frontier.unwrap_or(self.basis)
    }

    /// The label this workspace follows, for a command that reads it; refuses when the
    /// workspace shows one view and follows none.
    pub fn followed_label(&self, command: &str) -> Result<&str> {
        self.active_label.as_deref().ok_or_else(|| {
            crate::outcome::CliFailure::invalid(format!(
                "`wheat {command}` needs a label, and this workspace shows view {} and follows none; run `wheat switch <label>` first",
                self.effective_view()
            ))
        })
    }

    /// Applies the pending repository operation's outcome once its CAS installed the
    /// proposed head, and clears it.
    pub fn complete_repository_operation(&mut self) {
        let Some(pending) = self.pending_repository_operation.take() else {
            return;
        };
        if pending.rebinds {
            self.basis = pending.resulting_frontier;
            self.observed_label_binding = pending.resulting_frontier;
        }
        self.selected_frontier =
            (pending.resulting_frontier != self.basis).then_some(pending.resulting_frontier);
        self.selected_change = pending.selected_change;
    }

    /// The metadata file of the workspace at `root`.
    pub fn path(root: &Path) -> PathBuf {
        root.join(CONTROL_DIR).join(WORKSPACE_METADATA_FILE)
    }

    pub fn read(root: &Path) -> Result<Self> {
        Self::read_from_control(&open_control(root)?, root)
    }

    /// Reads through an already-open control directory. `root` is only for diagnostics.
    pub(crate) fn read_from_control(directory: &File, root: &Path) -> Result<Self> {
        let path = Self::path(root);
        let file = open_regular_metadata(directory, WORKSPACE_METADATA_FILE)
            .with_context(|| format!("read {}", path.display()))?;
        Self::decode(&read_metadata_bytes(&file, &path)?)
            .with_context(|| format!("unsupported Wheat workspace metadata at {}", path.display()))
    }

    /// Re-establishes the durability of matching metadata after an ambiguous
    /// publication. The workspace lock holds the control directory and excludes
    /// cooperating writers; use the exact inode whose contents were checked.
    pub(crate) fn settle_observed(&self, control: &File, root: &Path) -> Result<()> {
        let path = Self::path(root);
        let file = open_regular_metadata(control, WORKSPACE_METADATA_FILE)
            .with_context(|| format!("open {} for recovery", path.display()))?;
        let observed = Self::decode(&read_metadata_bytes(&file, &path)?)?;
        anyhow::ensure!(
            observed == *self,
            "workspace metadata changed during recovery"
        );
        let barrier = PublicationBarrier::new("client.workspace-metadata.observed", &file)?;
        barrier.sync_directory(control)?;
        barrier.finish()?.acknowledge();
        Ok(())
    }

    /// Decodes a workspace metadata file's bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let record = decode_workspace_metadata(bytes)?;
        Ok(Self {
            workspace_id: record.workspace_id,
            registration_token: record.registration_token,
            store: WorkspaceStore {
                path: PathBuf::from(record.store_path),
                store_id: record.store_id,
            },
            active_label: record.active_label,
            basis: record.basis,
            observed_label_binding: record.observed_label_binding,
            selected_frontier: record.selected_frontier,
            materialized: record.materialized.map(MaterializedState::from),
            selected_change: record.selected_change,
            pending_repository_operation: record.pending_repository_operation.map(|operation| {
                PendingRepositoryOperation {
                    expected_head: operation.cas.expected_head.into(),
                    proposed_head: operation.cas.proposed_head.into(),
                    resulting_frontier: operation.cas.resulting_frontier,
                    selected_change: operation.selected_change,
                    rebinds: operation.rebinds,
                }
            }),
        })
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let Some(store_path) = self.store.path.to_str() else {
            bail!(
                "workspace store path {} is not UTF-8",
                self.store.path.display()
            );
        };
        Ok(encode_workspace_metadata(&WorkspaceMetadataRecord {
            workspace_id: self.workspace_id,
            registration_token: self.registration_token,
            store_path: store_path.to_owned(),
            store_id: self.store.store_id,
            active_label: self.active_label.clone(),
            basis: self.basis,
            observed_label_binding: self.observed_label_binding,
            selected_frontier: self.selected_frontier,
            materialized: self
                .materialized
                .as_ref()
                .map(MaterializedRootsRecord::from),
            selected_change: self.selected_change,
            pending_repository_operation: self.pending_repository_operation.as_ref().map(
                |operation| PendingRepositoryOperationRecord {
                    cas: PendingRepositoryCasRecord {
                        expected_head: operation.expected_head.into(),
                        proposed_head: operation.proposed_head.into(),
                        resulting_frontier: operation.resulting_frontier,
                    },
                    selected_change: operation.selected_change,
                    rebinds: operation.rebinds,
                },
            ),
        })?)
    }

    /// Creates the workspace's `.wheat` directory and its metadata. The directory may
    /// already exist only to hold the workspace's own store, and nothing else.
    pub fn initialize(&self, root: &Path) -> Result<()> {
        let control = root.join(CONTROL_DIR);
        let bytes = self.encode()?;
        let root = open_root(root)?;
        let created = match sys::make_directory_at(&root, CONTROL_DIR, 0o777) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("create workspace control directory {}", control.display())
                });
            }
        };
        let directory = sys::open_directory_at(&root, CONTROL_DIR)
            .with_context(|| format!("open workspace control directory {}", control.display()))?;
        if !created {
            let mut entries = sys::read_open_directory(&directory)
                .with_context(|| format!("read {}", control.display()))?;
            anyhow::ensure!(
                entries
                    .next()
                    .transpose()?
                    .is_some_and(|name| name == WORKSPACE_STORE_DIR)
                    && entries.next().transpose()?.is_none()
                    && sys::entry_kind_at(&directory, WORKSPACE_STORE_DIR)?
                        == Some(EntryKind::Directory),
                "workspace control directory {} already exists",
                control.display()
            );
        }
        PreparedMetadata::new(directory, WORKSPACE_METADATA_FILE, &bytes)?.publish_with_parent(
            Rename::NoReplace,
            "client.workspace-metadata.initialize",
            Some(&root),
        )?;
        Ok(())
    }

    pub fn replace_prepared(&self, root: &Path) -> Result<PreparedWorkspaceMetadata> {
        let directory = open_control(root)?;
        PreparedWorkspaceMetadata::new(directory, &self.encode()?)
            .with_context(|| format!("prepare {}", Self::path(root).display()))
    }

    /// Prepares a replacement in the control directory already held by the caller.
    pub(crate) fn replace_prepared_in(
        &self,
        directory: &File,
    ) -> Result<PreparedWorkspaceMetadata> {
        Ok(PreparedWorkspaceMetadata::new(
            directory.try_clone()?,
            &self.encode()?,
        )?)
    }
}

impl PreparedWorkspaceMetadata {
    fn new(directory: File, bytes: &[u8]) -> io::Result<Self> {
        PreparedMetadata::new(directory, WORKSPACE_METADATA_FILE, bytes).map(Self)
    }

    pub fn publish(self) -> Result<(), WorkspaceMetadataPublishError> {
        self.0
            .publish(Rename::Replace, "client.workspace-metadata.replace")
    }
}

impl PreparedMetadata {
    pub(crate) fn new(
        directory: File,
        destination: &'static str,
        bytes: &[u8],
    ) -> io::Result<Self> {
        Self::new_with_mode(directory, destination, bytes, 0o600)
    }

    fn new_with_mode(
        directory: File,
        destination: &'static str,
        bytes: &[u8],
        mode: u32,
    ) -> io::Result<Self> {
        let name = format!(".{destination}-{}", Uuid::new_v4());
        let file = sys::open_file_at(
            &directory,
            &name,
            OpenFile {
                read: false,
                write: true,
                append: false,
                creation: Creation::New,
                mode,
            },
        )?;
        // Arm cleanup before writing so that a failed write or sync does not
        // leak the temporary entry.
        let mut prepared = Self {
            directory,
            destination,
            temporary: Some(TemporaryMetadata { name, file }),
        };
        let file = &mut prepared
            .temporary
            .as_mut()
            .expect("new metadata tempfile")
            .file;
        wheat_store::publication_fault::before("client.prepared-metadata.write")?;
        file.write_all(bytes)?;
        wheat_store::publication_fault::before("client.prepared-metadata.sync-file")?;
        file.sync_all()?;
        Ok(prepared)
    }

    pub(crate) fn publish(
        self,
        how: Rename,
        site: &'static str,
    ) -> Result<(), WorkspaceMetadataPublishError> {
        self.publish_with_parent(how, site, None)
    }

    pub(crate) fn publish_with_parent(
        mut self,
        how: Rename,
        site: &'static str,
        enclosing_parent: Option<&File>,
    ) -> Result<(), WorkspaceMetadataPublishError> {
        // Transfer cleanup ownership only after rename, but retain the same inode
        // as the witness for both the leaf and (on first install) its parent link.
        let temporary = self
            .temporary
            .take()
            .expect("unpublished metadata has a temp file");
        let publish = || {
            let barrier = PublicationBarrier::new(site, &temporary.file)?;
            barrier.check_directory(&self.directory)?;
            if let Some(parent) = enclosing_parent {
                barrier.check_directory(parent)?;
            }
            self.rename(&temporary, how)?;
            Ok(barrier)
        };
        let barrier = match publish() {
            Ok(barrier) => barrier,
            Err(error) => {
                self.temporary = Some(temporary);
                return Err(WorkspaceMetadataPublishError::BeforePublish(error));
            }
        };
        barrier.mutated();
        let finish = || {
            barrier.sync_directory(&self.directory)?;
            if let Some(parent) = enclosing_parent {
                barrier.sync_held_ancestors(parent)?;
            }
            barrier.finish()?.acknowledge();
            Ok(())
        };
        finish().map_err(WorkspaceMetadataPublishError::PublishedButUnsynced)
    }

    fn rename(&self, temporary: &TemporaryMetadata, how: Rename) -> io::Result<()> {
        if !temporary.is_current(&self.directory)? {
            return Err(io::Error::other("metadata temporary file changed"));
        }
        wheat_store::publication_fault::before("client.prepared-metadata.rename")?;
        sys::rename_at(
            &self.directory,
            &temporary.name,
            &self.directory,
            self.destination,
            how,
        )
    }
}

impl Drop for PreparedMetadata {
    fn drop(&mut self) {
        if let Some(temporary) = &self.temporary
            && temporary.is_current(&self.directory).unwrap_or(false)
        {
            let _ = wheat_store::publication_fault::before("client.prepared-metadata.unlink")
                .and_then(|()| sys::remove_file_at(&self.directory, &temporary.name));
        }
    }
}

impl TemporaryMetadata {
    // POSIX cannot condition a rename or unlink on the entry's inode. Reject
    // substitutions we can observe; even a concurrent name change cannot redirect
    // an operation out of the pinned directory.
    fn is_current(&self, directory: &File) -> io::Result<bool> {
        let current = sys::open_file_at(directory, &self.name, OpenFile::READ)?;
        Ok(sys::same_file(&current.metadata()?, &self.file.metadata()?))
    }
}

fn open_root(root: &Path) -> Result<File> {
    sys::open_directory(root).with_context(|| format!("open workspace root {}", root.display()))
}

fn open_control(root: &Path) -> Result<File> {
    sys::open_directory_at(&open_root(root)?, CONTROL_DIR).with_context(|| {
        format!(
            "open workspace control directory {}",
            root.join(CONTROL_DIR).display()
        )
    })
}

fn open_regular_metadata(directory: &File, name: &str) -> io::Result<File> {
    let file = sys::open_file_at(directory, name, OpenFile::READ)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "workspace metadata is not a regular file",
        ));
    }
    Ok(file)
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    read_metadata_bytes(&file, path)
}

fn read_metadata_bytes(file: &File, path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        bail!("{} exceeds {MAX_METADATA_BYTES} bytes", path.display());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn checked_store_adoption_repeats_the_terminal_barrier_without_rewriting_identity() {
        use wheat_store::publication_fault::capture;
        let root = tempfile::tempdir().unwrap();
        let original = StoreMetadata::create(root.path()).unwrap();
        let (inspection, read_sites) = capture(None, || StoreMetadata::read(root.path()));
        assert_eq!(inspection.unwrap(), original);
        assert!(read_sites.is_empty());
        let adopt = || StoreMetadata::adopt_for_workspace(root.path());
        let (normal, sites) = capture(None, adopt);
        assert_eq!(normal.unwrap(), original);
        assert_eq!(sites.last(), Some(&"durability.device-flush"));
        for cut in [0, sites.len() - 1] {
            let (failed, trace) = capture(Some(cut), adopt);
            assert!(failed.is_err());
            assert_eq!(trace, sites[..=cut]);
            assert_eq!(StoreMetadata::read(root.path()).unwrap(), original);
        }
        assert_eq!(adopt().unwrap(), original);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn store_metadata_creation_refuses_a_symlinked_root_or_identity() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let linked = root.path().join("store");
        symlink(outside.path(), &linked).unwrap();

        assert!(StoreMetadata::create(&linked).is_err());
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());

        let outside_identity = outside.path().join(STORE_METADATA_FILE);
        fs::write(&outside_identity, b"outside identity").unwrap();
        let identity_link = root.path().join(STORE_METADATA_FILE);
        symlink(&outside_identity, &identity_link).unwrap();
        assert!(StoreMetadata::create(root.path()).is_err());
        assert_eq!(fs::read_link(identity_link).unwrap(), outside_identity);
        assert_eq!(fs::read(outside_identity).unwrap(), b"outside identity");
    }

    #[test]
    fn store_metadata_creation_returned_error_sweep() {
        use wheat_store::publication_fault::capture;

        let setup = || {
            let root = tempfile::tempdir().unwrap();
            fs::write(root.path().join(".store.meta-unowned"), b"keep").unwrap();
            root
        };
        let baseline = setup();
        let (result, sites) = capture(None, || StoreMetadata::create(baseline.path()));
        result.unwrap();
        assert_eq!(sites.len(), 5, "{sites:?}");
        assert_eq!(sites[4], "durability.device-flush");
        for (ordinal, site) in sites.iter().enumerate() {
            let root = setup();
            let (result, reached) = capture(Some(ordinal), || StoreMetadata::create(root.path()));
            let label = format!("{ordinal}: {site}, trace {reached:?}");
            assert_eq!(reached.get(ordinal), Some(site), "{label}");
            let error = result.expect_err(&label);
            let path = root.path().join(STORE_METADATA_FILE);
            if site.starts_with("durability.") {
                // Once published, a valid identity is authoritative even if the
                // directory sync reports that it may not survive a crash.
                assert!(
                    matches!(
                        error.downcast_ref::<WorkspaceMetadataPublishError>(),
                        Some(WorkspaceMetadataPublishError::PublishedButUnsynced(_))
                    ),
                    "{label}"
                );
                let bytes = fs::read(&path).unwrap();
                let identity = StoreMetadata::read(root.path()).unwrap();
                assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2, "{label}");
                let retry = StoreMetadata::create(root.path()).expect_err(&label);
                assert!(
                    matches!(
                        retry.downcast_ref::<WorkspaceMetadataPublishError>(),
                        Some(WorkspaceMetadataPublishError::BeforePublish(error)) if error.kind() == io::ErrorKind::AlreadyExists
                    ),
                    "{label}: {retry:#}"
                );
                assert_eq!(fs::read(&path).unwrap(), bytes, "{label}");
                assert_eq!(
                    StoreMetadata::read(root.path()).unwrap(),
                    identity,
                    "{label}"
                );
            } else {
                assert_eq!(
                    fs::symlink_metadata(&path).unwrap_err().kind(),
                    io::ErrorKind::NotFound,
                    "{label}"
                );
                assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1, "{label}");
                let created = StoreMetadata::create(root.path()).unwrap();
                assert_eq!(
                    StoreMetadata::read(root.path()).unwrap(),
                    created,
                    "{label}"
                );
            }
            assert_eq!(
                fs::read(root.path().join(".store.meta-unowned")).unwrap(),
                b"keep",
                "{label}"
            );
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2, "{label}");
        }
    }

    #[test]
    fn store_metadata_existing_identity_cleanup_returned_error_sweep() {
        use wheat_store::publication_fault::capture;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(STORE_METADATA_FILE);
        let original = StoreMetadata::create(root.path()).unwrap();
        let bytes = fs::read(&path).unwrap();
        let (result, sites) = capture(None, || StoreMetadata::create(root.path()));
        result.unwrap_err();
        assert_eq!(sites.len(), 4, "{sites:?}");
        // No-replace naturally fails, reaching best-effort cleanup without a
        // second injected error. This is the extra site beyond creation.
        let unlink = sites
            .iter()
            .position(|site| *site == "client.prepared-metadata.unlink")
            .unwrap();
        let (result, reached) = capture(Some(unlink), || StoreMetadata::create(root.path()));
        let error = result.unwrap_err();
        assert_eq!(reached, sites);
        assert!(
            matches!(
                error.downcast_ref::<WorkspaceMetadataPublishError>(),
                Some(WorkspaceMetadataPublishError::BeforePublish(error)) if error.kind() == io::ErrorKind::AlreadyExists
            ),
            "{error:#}"
        );
        let temporary = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|entry| *entry != path)
            .expect("the injected unlink failure leaves a temporary entry");
        fs::remove_file(&temporary).unwrap();
        fs::write(&temporary, b"new owner").unwrap();
        StoreMetadata::create(root.path()).unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(StoreMetadata::read(root.path()).unwrap(), original);
        assert_eq!(fs::read(temporary).unwrap(), b"new owner");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn store_metadata_round_trips_and_refuses_other_bytes() {
        let root = tempfile::tempdir().unwrap();
        let created = StoreMetadata::create(root.path()).unwrap();
        assert_eq!(StoreMetadata::read(root.path()).unwrap(), created);
        let path = root.path().join(STORE_METADATA_FILE);
        assert!(StoreMetadata::create(root.path()).is_err());
        assert_eq!(StoreMetadata::read(root.path()).unwrap(), created);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.push(0);
        std::fs::write(&path, &bytes).unwrap();
        assert!(StoreMetadata::read(root.path()).is_err());
        std::fs::write(&path, vec![0; MAX_METADATA_BYTES as usize + 1]).unwrap();
        let error = StoreMetadata::read(root.path()).unwrap_err();
        assert!(format!("{error:#}").contains("exceeds"), "{error:#}");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn prepared_workspace_metadata_publishes_atomically() {
        let root = tempfile::tempdir().unwrap();
        let store_id = Uuid::now_v7();
        let basis = ViewId::from_digest([3; 32]);
        let original = WorkspaceMetadata::new(
            PathBuf::from("/store"),
            store_id,
            Some("main".into()),
            basis,
            None,
        );
        original.initialize(root.path()).unwrap();
        let mut replacement = original.clone();
        replacement.selected_frontier = Some(ViewId::from_digest([4; 32]));
        replacement
            .replace_prepared(root.path())
            .unwrap()
            .publish()
            .unwrap();
        assert_eq!(WorkspaceMetadata::read(root.path()).unwrap(), replacement);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn initial_workspace_metadata_syncs_control_and_root_before_device_flush() {
        use wheat_store::publication_fault::capture;

        let directory_sync = if cfg!(target_os = "macos") {
            "durability.fsync"
        } else {
            "durability.directory-sync"
        };

        let run = |cut| {
            let root = tempfile::tempdir().unwrap();
            let metadata = example_workspace();
            let (result, sites) = capture(cut, || metadata.initialize(root.path()));
            assert_eq!(WorkspaceMetadata::read(root.path()).unwrap(), metadata);
            (result, sites)
        };
        let (result, sites) = run(None);
        result.unwrap();
        assert_eq!(sites[2], "client.prepared-metadata.rename");
        assert_eq!(sites.last(), Some(&"durability.device-flush"));
        let directory_barriers = &sites[3..sites.len() - 1];
        assert!(
            directory_barriers.len() >= 3,
            "must also sync the workspace root's enclosing directory: {sites:?}"
        );
        assert!(
            directory_barriers
                .iter()
                .all(|site| *site == directory_sync)
        );
        for cut in 3..sites.len() {
            let (result, reached) = run(Some(cut));
            assert_eq!(reached, sites[..=cut]);
            assert!(matches!(
                result
                    .unwrap_err()
                    .downcast_ref::<WorkspaceMetadataPublishError>(),
                Some(WorkspaceMetadataPublishError::PublishedButUnsynced(_))
            ));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn example_workspace() -> WorkspaceMetadata {
        WorkspaceMetadata::new(
            PathBuf::from("/store"),
            Uuid::now_v7(),
            Some("main".into()),
            ViewId::from_digest([1; 32]),
            None,
        )
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn workspace_metadata_refuses_a_symlink_as_the_root() {
        use std::os::unix::fs::symlink;

        let roots = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), roots.path().join("root")).unwrap();
        let metadata = example_workspace();
        let spellings = ["root", "root/", "root/."];
        for spelling in spellings {
            assert!(
                metadata.initialize(&roots.path().join(spelling)).is_err(),
                "{spelling}"
            );
        }
        assert!(!outside.path().join(".wheat").exists());
        metadata.initialize(outside.path()).unwrap();
        for spelling in spellings {
            let root = roots.path().join(spelling);
            assert!(WorkspaceMetadata::read(&root).is_err(), "{spelling}");
            assert!(metadata.replace_prepared(&root).is_err(), "{spelling}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn workspace_metadata_refuses_a_symlink_as_the_control_directory() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(outside.path().join(WORKSPACE_STORE_DIR)).unwrap();
        symlink(outside.path(), root.path().join(".wheat")).unwrap();
        let metadata = example_workspace();
        assert!(metadata.initialize(root.path()).is_err());
        let outside_metadata = outside.path().join(WORKSPACE_METADATA_FILE);
        assert!(!outside_metadata.exists());
        fs::write(&outside_metadata, metadata.encode().unwrap()).unwrap();
        assert!(WorkspaceMetadata::read(root.path()).is_err());
        assert!(metadata.replace_prepared(root.path()).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn workspace_metadata_does_not_read_through_a_metadata_symlink() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let metadata = example_workspace();
        metadata.initialize(outside.path()).unwrap();
        fs::create_dir(root.path().join(".wheat")).unwrap();
        symlink(
            WorkspaceMetadata::path(outside.path()),
            WorkspaceMetadata::path(root.path()),
        )
        .unwrap();
        assert!(WorkspaceMetadata::read(root.path()).is_err());

        // An atomic replacement unlinks the symlink itself without writing through it.
        let replacement = example_workspace();
        replacement
            .replace_prepared(root.path())
            .unwrap()
            .publish()
            .unwrap();
        assert_eq!(WorkspaceMetadata::read(root.path()).unwrap(), replacement);
        assert_eq!(WorkspaceMetadata::read(outside.path()).unwrap(), metadata);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn prepared_workspace_metadata_stays_in_its_open_control_directory() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let metadata = example_workspace();
        metadata.initialize(root.path()).unwrap();
        let replacement = example_workspace();
        let prepared = replacement.replace_prepared(root.path()).unwrap();

        // Move the root out of the way, then move its opened control directory
        // too. Neither path may be resolved again during publication.
        let parent = tempfile::tempdir().unwrap();
        let moved_root = parent.path().join("moved-root");
        fs::rename(root.path(), &moved_root).unwrap();
        let moved_control = parent.path().join("moved-control");
        fs::rename(moved_root.join(".wheat"), &moved_control).unwrap();
        fs::create_dir(root.path()).unwrap();
        symlink(outside.path(), root.path().join(".wheat")).unwrap();

        prepared.publish().unwrap();
        let bytes = fs::read(moved_control.join(WORKSPACE_METADATA_FILE)).unwrap();
        assert_eq!(WorkspaceMetadata::decode(&bytes).unwrap(), replacement);
        assert_eq!(fs::read_dir(moved_control).unwrap().count(), 1);
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn workspace_metadata_uses_the_control_handle_already_held_by_the_caller() {
        let root = tempfile::tempdir().unwrap();
        let original = example_workspace();
        original.initialize(root.path()).unwrap();
        let control = open_control(root.path()).unwrap();
        fs::rename(root.path().join(CONTROL_DIR), root.path().join("moved")).unwrap();
        let new_control = root.path().join(CONTROL_DIR);
        fs::create_dir(&new_control).unwrap();
        let unrelated = example_workspace();
        fs::write(
            new_control.join(WORKSPACE_METADATA_FILE),
            unrelated.encode().unwrap(),
        )
        .unwrap();

        assert_eq!(
            WorkspaceMetadata::read_from_control(&control, root.path()).unwrap(),
            original
        );
        let replacement = example_workspace();
        replacement
            .replace_prepared_in(&control)
            .unwrap()
            .publish()
            .unwrap();
        assert_eq!(
            WorkspaceMetadata::read_from_control(&control, root.path()).unwrap(),
            replacement
        );
        assert_eq!(WorkspaceMetadata::read(root.path()).unwrap(), unrelated);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn dropping_prepared_workspace_metadata_cleans_only_its_open_directory() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let original = example_workspace();
        original.initialize(root.path()).unwrap();
        let prepared = example_workspace().replace_prepared(root.path()).unwrap();
        let control = root.path().join(".wheat");
        let name = fs::read_dir(&control)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .find(|name| name != WORKSPACE_METADATA_FILE)
            .unwrap();

        let moved = root.path().join("moved-control");
        fs::rename(&control, &moved).unwrap();
        symlink(outside.path(), &control).unwrap();
        fs::write(outside.path().join(&name), b"outside").unwrap();
        drop(prepared);

        assert!(!moved.join(&name).exists());
        assert_eq!(fs::read(outside.path().join(&name)).unwrap(), b"outside");
        let bytes = fs::read(moved.join(WORKSPACE_METADATA_FILE)).unwrap();
        assert_eq!(WorkspaceMetadata::decode(&bytes).unwrap(), original);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn prepared_workspace_metadata_refuses_a_replaced_temporary_entry() {
        let root = tempfile::tempdir().unwrap();
        let original = example_workspace();
        original.initialize(root.path()).unwrap();
        let prepared = example_workspace().replace_prepared(root.path()).unwrap();
        let control = root.path().join(".wheat");
        let temporary = fs::read_dir(&control)
            .unwrap()
            .map(|entry| entry.unwrap())
            .find(|entry| entry.file_name() != WORKSPACE_METADATA_FILE)
            .unwrap()
            .path();
        fs::remove_file(&temporary).unwrap();
        fs::write(&temporary, b"not this operation's file").unwrap();

        assert!(matches!(
            prepared.publish(),
            Err(WorkspaceMetadataPublishError::BeforePublish(_))
        ));
        assert_eq!(fs::read(&temporary).unwrap(), b"not this operation's file");
        assert_eq!(WorkspaceMetadata::read(root.path()).unwrap(), original);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn workspace_metadata_initializes_only_an_owned_control_directory() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let control = root.path().join(".wheat");
        let store = control.join(WORKSPACE_STORE_DIR);
        let metadata = example_workspace();
        fs::create_dir(&control).unwrap();
        symlink(outside.path(), &store).unwrap();
        assert!(metadata.initialize(root.path()).is_err());

        fs::remove_file(&store).unwrap();
        fs::create_dir(&store).unwrap();
        fs::write(control.join("unexpected"), b"unowned").unwrap();
        assert!(metadata.initialize(root.path()).is_err());
        assert!(!WorkspaceMetadata::path(root.path()).exists());

        fs::remove_file(control.join("unexpected")).unwrap();
        metadata.initialize(root.path()).unwrap();
        assert!(example_workspace().initialize(root.path()).is_err());
        assert_eq!(WorkspaceMetadata::read(root.path()).unwrap(), metadata);
        assert_eq!(fs::read_dir(&control).unwrap().count(), 2);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn workspace_metadata_round_trips_every_root_and_effective_view() {
        let root = tempfile::tempdir().unwrap();
        let basis = ViewId::from_digest([7; 32]);
        let frontier = ViewId::from_digest([8; 32]);
        let head = SerializedHead {
            generation: 9,
            envelope: RepositoryEnvelopeId::from_digest([9; 32]),
        };
        let mut metadata = WorkspaceMetadata::new(
            PathBuf::from("/store"),
            Uuid::now_v7(),
            Some("main".into()),
            basis,
            Some(frontier),
        );
        metadata.selected_change = Some(wheat_core::ChangeId::new());
        metadata.materialized = Some(MaterializedState {
            repository_head: head,
            view: frontier,
            tree: TreeId::from_digest([10; 32]),
        });
        metadata.pending_repository_operation = Some(PendingRepositoryOperation {
            expected_head: head,
            proposed_head: SerializedHead {
                generation: 10,
                envelope: RepositoryEnvelopeId::from_digest([11; 32]),
            },
            resulting_frontier: basis,
            selected_change: None,
            rebinds: true,
        });
        metadata.initialize(root.path()).unwrap();
        assert_eq!(WorkspaceMetadata::read(root.path()).unwrap(), metadata);
        assert_eq!(metadata.effective_view(), frontier);
        let bytes = std::fs::read(WorkspaceMetadata::path(root.path())).unwrap();
        assert_eq!(WorkspaceMetadata::decode(&bytes).unwrap(), metadata);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_metadata_refuses_a_store_path_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;

        let root = tempfile::tempdir().unwrap();
        let metadata = WorkspaceMetadata::new(
            PathBuf::from(std::ffi::OsStr::from_bytes(b"/store-\xff")),
            Uuid::now_v7(),
            Some("main".into()),
            ViewId::from_digest([1; 32]),
            None,
        );
        let error = metadata.initialize(root.path()).unwrap_err();
        assert!(format!("{error:#}").contains("not UTF-8"), "{error:#}");
        assert!(!root.path().join(".wheat").exists());
    }
}
