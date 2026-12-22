//! Durable, store-local workspace roots for conservative collection.
//!
//! Registry documents are deliberately independent of workspace metadata: a workspace can
//! disappear or become unreadable without silently removing its last durable storage roots.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wheat_core::{
    ChangeId, MaterializedRootsRecord, PendingRepositoryCasRecord, RepositoryEnvelopeId,
    RepositoryRootRecord, TreeId, ViewId, WorkspacePinRecord, decode_workspace_pin,
    encode_workspace_pin,
};

use wheat_store::PublicationBarrier;

use crate::{sys, workspace_metadata::WorkspaceMetadata};

const REGISTRY_DIRECTORY: &str = "workspaces";
/// A pin's file name is its workspace ID with this extension.
const PIN_EXTENSION: &str = ".pin";
const REGISTRY_LOCK: &str = "workspace-registry.lock";
const PIN_TEMP_PREFIX: &str = ".workspace-pin-";
const PIN_TEMP_SUFFIX: &str = ".tmp";
const MAX_DOCUMENT_BYTES: u64 = 64 * 1024;
const MAX_REGISTRY_ENTRIES: usize = 4096;
const MAX_ROOTS_PER_KIND: usize = 64;

/// A repository head retained by a workspace, including the generation used for CAS.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryRoot {
    pub generation: u64,
    pub envelope: RepositoryEnvelopeId,
}

/// Roots describing the last stable state of a workspace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StableWorkspaceRoots {
    pub basis: ViewId,
    pub observed_label_binding: ViewId,
    pub selected_frontier: Option<ViewId>,
    pub selected_change: Option<ChangeId>,
    pub materialized: Option<MaterializationRoots>,
}

/// Roots needed to preserve an already materialized or in-flight materialization state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterializationRoots {
    pub repository_head: RepositoryRoot,
    pub view: ViewId,
    pub tree: TreeId,
}

/// Both sides of an in-flight repository compare-and-swap must remain live until recovery.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingRepositoryCasRoots {
    pub expected_head: RepositoryRoot,
    pub proposed_head: RepositoryRoot,
    pub resulting_frontier: ViewId,
}

/// The pin stored at `workspaces/<workspace-id>.pin`. Serde serves only the rewrite
/// transaction journal, which holds a workspace's old and new pins while a rewrite
/// is in flight.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspacePin {
    pub store_id: Uuid,
    pub workspace_id: Uuid,
    pub registration_token: Uuid,
    pub workspace_path: PathBuf,
    pub stable: StableWorkspaceRoots,
    pub pending_materialization: Option<MaterializationRoots>,
    pub pending_repository_cas: Option<PendingRepositoryCasRoots>,
}

/// Typed union consumed by a future collector. Sets make repeated roots harmless and ordered.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkspaceRootSet {
    pub repository_envelopes: BTreeSet<RepositoryEnvelopeId>,
    pub views: BTreeSet<ViewId>,
    pub trees: BTreeSet<TreeId>,
    pub changes: BTreeSet<ChangeId>,
}

/// Access to one store's registry. Every operation validates the store identity.
#[derive(Clone, Debug)]
pub struct WorkspaceRegistry {
    store_root: PathBuf,
    store_id: Uuid,
}

impl WorkspacePin {
    pub fn new(
        store_id: Uuid,
        workspace_id: Uuid,
        registration_token: Uuid,
        workspace_path: PathBuf,
        stable: StableWorkspaceRoots,
    ) -> Self {
        Self {
            store_id,
            workspace_id,
            registration_token,
            workspace_path,
            stable,
            pending_materialization: None,
            pending_repository_cas: None,
        }
    }

    pub fn roots(&self) -> WorkspaceRootSet {
        let mut roots = WorkspaceRootSet::default();
        roots.views.insert(self.stable.basis);
        roots.views.insert(self.stable.observed_label_binding);
        roots.views.extend(self.stable.selected_frontier);
        roots.changes.extend(self.stable.selected_change);
        if let Some(materialized) = self.stable.materialized {
            roots.insert_materialization(materialized);
        }
        if let Some(materialization) = self.pending_materialization {
            roots.insert_materialization(materialization);
        }
        if let Some(cas) = self.pending_repository_cas {
            roots.insert_repository(cas.expected_head);
            roots.insert_repository(cas.proposed_head);
            roots.views.insert(cas.resulting_frontier);
        }
        roots
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let workspace_path = self.workspace_path.to_str().with_context(|| {
            format!(
                "workspace path {} is not UTF-8",
                self.workspace_path.display()
            )
        })?;
        Ok(encode_workspace_pin(&WorkspacePinRecord {
            store_id: self.store_id,
            workspace_id: self.workspace_id,
            registration_token: self.registration_token,
            workspace_path: workspace_path.to_owned(),
            basis: self.stable.basis,
            observed_label_binding: self.stable.observed_label_binding,
            selected_frontier: self.stable.selected_frontier,
            selected_change: self.stable.selected_change,
            materialized: self.stable.materialized.map(MaterializationRoots::record),
            pending_materialization: self
                .pending_materialization
                .map(MaterializationRoots::record),
            pending_repository_cas: self.pending_repository_cas.map(|cas| {
                PendingRepositoryCasRecord {
                    expected_head: cas.expected_head.record(),
                    proposed_head: cas.proposed_head.record(),
                    resulting_frontier: cas.resulting_frontier,
                }
            }),
        })?)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let record = decode_workspace_pin(bytes)?;
        Ok(Self {
            store_id: record.store_id,
            workspace_id: record.workspace_id,
            registration_token: record.registration_token,
            workspace_path: PathBuf::from(record.workspace_path),
            stable: StableWorkspaceRoots {
                basis: record.basis,
                observed_label_binding: record.observed_label_binding,
                selected_frontier: record.selected_frontier,
                selected_change: record.selected_change,
                materialized: record.materialized.map(MaterializationRoots::from_record),
            },
            pending_materialization: record
                .pending_materialization
                .map(MaterializationRoots::from_record),
            pending_repository_cas: record.pending_repository_cas.map(|cas| {
                PendingRepositoryCasRoots {
                    expected_head: RepositoryRoot::from_record(cas.expected_head),
                    proposed_head: RepositoryRoot::from_record(cas.proposed_head),
                    resulting_frontier: cas.resulting_frontier,
                }
            }),
        })
    }

    fn validate(&self, expected_store_id: Uuid, expected_workspace_id: Uuid) -> Result<()> {
        ensure!(
            !self.store_id.is_nil(),
            "workspace pin has a nil store identity"
        );
        ensure!(
            self.store_id == expected_store_id,
            "workspace pin belongs to store {}, expected {}",
            self.store_id,
            expected_store_id
        );
        ensure!(
            !self.workspace_id.is_nil(),
            "workspace pin has a nil workspace identity"
        );
        ensure!(
            self.workspace_id == expected_workspace_id,
            "workspace pin identity {} does not match filename identity {}",
            self.workspace_id,
            expected_workspace_id
        );
        ensure!(
            !self.registration_token.is_nil(),
            "workspace pin has a nil registration token"
        );
        ensure!(
            self.workspace_path.is_absolute(),
            "workspace pin path must be absolute"
        );
        let roots = self.roots();
        ensure!(
            roots.repository_envelopes.len() <= MAX_ROOTS_PER_KIND,
            "workspace pin has too many repository roots"
        );
        ensure!(
            roots.views.len() <= MAX_ROOTS_PER_KIND,
            "workspace pin has too many view roots"
        );
        ensure!(
            roots.trees.len() <= MAX_ROOTS_PER_KIND,
            "workspace pin has too many tree roots"
        );
        ensure!(
            roots.changes.len() <= MAX_ROOTS_PER_KIND,
            "workspace pin has too many change roots"
        );
        Ok(())
    }
}

impl RepositoryRoot {
    fn record(self) -> RepositoryRootRecord {
        RepositoryRootRecord {
            generation: self.generation,
            envelope: self.envelope,
        }
    }

    fn from_record(record: RepositoryRootRecord) -> Self {
        Self {
            generation: record.generation,
            envelope: record.envelope,
        }
    }
}

impl MaterializationRoots {
    fn record(self) -> MaterializedRootsRecord {
        MaterializedRootsRecord {
            repository_head: self.repository_head.record(),
            view: self.view,
            tree: self.tree,
        }
    }

    fn from_record(record: MaterializedRootsRecord) -> Self {
        Self {
            repository_head: RepositoryRoot::from_record(record.repository_head),
            view: record.view,
            tree: record.tree,
        }
    }
}

impl WorkspaceRootSet {
    /// Collector-facing API; GC consumes this in the next maintenance slice.
    pub fn union_with(&mut self, other: Self) {
        self.repository_envelopes.extend(other.repository_envelopes);
        self.views.extend(other.views);
        self.trees.extend(other.trees);
        self.changes.extend(other.changes);
    }

    fn insert_repository(&mut self, root: RepositoryRoot) {
        self.repository_envelopes.insert(root.envelope);
    }

    fn insert_materialization(&mut self, roots: MaterializationRoots) {
        self.insert_repository(roots.repository_head);
        self.views.insert(roots.view);
        self.trees.insert(roots.tree);
    }
}

impl WorkspaceRegistry {
    pub fn new(store_root: impl Into<PathBuf>, store_id: Uuid) -> Result<Self> {
        ensure!(
            !store_id.is_nil(),
            "workspace registry requires a non-nil store identity"
        );
        Ok(Self {
            store_root: store_root.into(),
            store_id,
        })
    }

    /// Atomically creates or replaces one workspace's pin while holding the store-local lock.
    pub fn publish(&self, pin: &WorkspacePin) -> Result<()> {
        pin.validate(self.store_id, pin.workspace_id)?;
        let lock = self.lock()?;
        let directory = self.ensure_registry_directory(&lock.store)?;
        self.publish_pin(&lock.store, &directory, pin)
    }

    fn publish_pin(&self, store: &File, directory: &File, pin: &WorkspacePin) -> Result<()> {
        let name = document_name(pin.workspace_id);
        let previous = match self.open_pin(directory, &name) {
            Ok(file) => Some(file),
            Err(error) if is_not_found(&error) => None,
            Err(error) => return Err(error),
        };
        if let Some(file) = &previous {
            let existing = self.read_pin(file, &name, pin.workspace_id)?;
            ensure!(
                existing.registration_token == pin.registration_token,
                "workspace registration token does not match the existing pin"
            );
            if existing.workspace_path != pin.workspace_path
                && existing.workspace_path.exists()
                && workspace_identity_matches(&existing.workspace_path, &existing)?
            {
                ensure!(
                    false,
                    "workspace identity is already active at {}; copied workspaces must be cloned to receive a new identity",
                    existing.workspace_path.display()
                );
            }
            if existing == *pin {
                let barrier = PublicationBarrier::new("client.workspace-pin.observed", file)?;
                Self::settle_pin(barrier, store, directory)?;
                return Ok(());
            }
        }
        let bytes = pin.encode()?;
        ensure!(
            bytes.len() as u64 <= MAX_DOCUMENT_BYTES,
            "workspace pin is too large"
        );

        let mut temporary = TemporaryPin::create(directory).with_context(|| {
            format!(
                "create workspace pin temporary file in {}",
                self.store_root.join(REGISTRY_DIRECTORY).display()
            )
        })?;
        temporary.file.write_all(&bytes)?;
        temporary.file.sync_all()?;
        temporary
            .publish(store, &name, previous.as_ref())
            .with_context(|| format!("publish workspace pin {}", self.pin_path(&name).display()))
    }

    fn settle_pin(
        barrier: PublicationBarrier<'_>,
        store: &File,
        directory: &File,
    ) -> io::Result<()> {
        // A visible registry directory is not proof its enclosing link survived
        // a previous failed publication. Replay both syncs on an unchanged pin.
        barrier.check_directory(store)?;
        barrier.sync_directory(directory)?;
        barrier.sync_directory(store)?;
        barrier.finish()?.acknowledge();
        Ok(())
    }

    pub fn read(&self, workspace_id: Uuid) -> Result<WorkspacePin> {
        ensure!(!workspace_id.is_nil(), "workspace identity must not be nil");
        let lock = self.lock()?;
        let directory = self.registry_directory(&lock.store)?;
        let name = document_name(workspace_id);
        self.read_pin(&self.open_pin(&directory, &name)?, &name, workspace_id)
    }

    pub fn remove(&self, workspace_id: Uuid, registration_token: Uuid) -> Result<()> {
        ensure!(!workspace_id.is_nil(), "workspace identity must not be nil");
        ensure!(
            !registration_token.is_nil(),
            "registration token must not be nil"
        );
        let lock = self.lock()?;
        let directory = self.registry_directory(&lock.store)?;
        self.remove_pin(&directory, workspace_id, registration_token)
    }

    fn remove_pin(
        &self,
        directory: &File,
        workspace_id: Uuid,
        registration_token: Uuid,
    ) -> Result<()> {
        let name = document_name(workspace_id);
        let file = self.open_pin(directory, &name)?;
        let pin = self.read_pin(&file, &name, workspace_id)?;
        ensure!(
            pin.registration_token == registration_token,
            "workspace registration changed before pin removal"
        );
        ensure!(
            named_file_is_current(directory, &name, &file)?,
            "workspace pin changed before removal: {}",
            self.pin_path(&name).display()
        );
        let barrier = PublicationBarrier::new("client.workspace-pin.remove", &file)?;
        barrier.check_directory(directory)?;
        sys::remove_file_at(directory, &name)
            .with_context(|| format!("remove workspace pin {}", self.pin_path(&name).display()))?;
        barrier.mutated();
        barrier.sync_directory(directory)?;
        barrier.finish()?.acknowledge();
        Ok(())
    }

    /// Returns validated pins in workspace-id order, failing closed on unknown registry entries.
    pub fn enumerate(&self) -> Result<Vec<WorkspacePin>> {
        let lock = self.lock()?;
        let directory = self.registry_directory(&lock.store)?;
        let mut entries = Vec::new();
        let mut scanned_entries = 0_usize;
        for entry in sys::read_open_directory(&directory).with_context(|| {
            format!(
                "enumerate workspace registry {}",
                self.store_root.join(REGISTRY_DIRECTORY).display()
            )
        })? {
            scanned_entries = scanned_entries
                .checked_add(1)
                .context("workspace registry entry count overflowed")?;
            ensure!(
                scanned_entries <= MAX_REGISTRY_ENTRIES,
                "workspace registry exceeds the {MAX_REGISTRY_ENTRIES}-entry limit"
            );
            let name = entry?;
            let leaf = name
                .to_str()
                .context("workspace registry contains a non-UTF-8 filename")?;
            if leaf.starts_with(PIN_TEMP_PREFIX) && leaf.ends_with(PIN_TEMP_SUFFIX) {
                continue;
            }
            let workspace_id = workspace_id_from_name(leaf)?;
            entries.push((workspace_id, name));
        }
        entries.sort_unstable_by_key(|(workspace_id, _)| *workspace_id);
        entries
            .into_iter()
            .map(|(workspace_id, name)| {
                let name = name.to_str().expect("validated registry filename");
                self.read_pin(&self.open_pin(&directory, name)?, name, workspace_id)
            })
            .collect()
    }

    /// Collector-facing API; GC consumes this in the next maintenance slice.
    pub fn root_set(&self) -> Result<WorkspaceRootSet> {
        let mut roots = WorkspaceRootSet::default();
        for pin in self.enumerate()? {
            roots.union_with(pin.roots());
        }
        roots.union_with(crate::rewrite_transaction::pinned_roots(&self.store_root)?);
        Ok(roots)
    }

    // Diagnostic only. All registry leaf operations use the held directory.
    fn pin_path(&self, name: &str) -> PathBuf {
        self.store_root.join(REGISTRY_DIRECTORY).join(name)
    }

    fn open_pin(&self, directory: &File, name: &str) -> Result<File> {
        sys::open_file_at(directory, name, sys::OpenFile::READ)
            .with_context(|| format!("open workspace pin {}", self.pin_path(name).display()))
    }

    fn read_pin(&self, file: &File, name: &str, workspace_id: Uuid) -> Result<WorkspacePin> {
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file(),
            "workspace pin is not a regular file: {}",
            self.pin_path(name).display()
        );
        ensure!(
            metadata.len() <= MAX_DOCUMENT_BYTES,
            "workspace pin exceeds the {MAX_DOCUMENT_BYTES}-byte limit: {}",
            self.pin_path(name).display()
        );
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_DOCUMENT_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_DOCUMENT_BYTES,
            "workspace pin exceeds the {MAX_DOCUMENT_BYTES}-byte limit: {}",
            self.pin_path(name).display()
        );
        let pin = WorkspacePin::decode(&bytes)
            .with_context(|| format!("decode workspace pin {}", self.pin_path(name).display()))?;
        pin.validate(self.store_id, workspace_id)?;
        Ok(pin)
    }

    fn lock(&self) -> Result<RegistryLock> {
        let store = sys::open_directory(&self.store_root)
            .with_context(|| format!("open store directory {}", self.store_root.display()))?;
        let path = self.store_root.join(REGISTRY_LOCK);
        let file = sys::open_file_at(&store, REGISTRY_LOCK, sys::OpenFile::LOCK)
            .with_context(|| format!("open workspace registry lock {}", path.display()))?;
        ensure!(
            sys::verified_path::single_link(&file)?,
            "workspace registry lock must be a regular file with one link: {}",
            path.display()
        );
        file.lock()
            .with_context(|| format!("lock workspace registry {}", path.display()))?;
        ensure!(
            named_file_is_current(&store, REGISTRY_LOCK, &file)?,
            "workspace registry lock changed while acquiring it: {}",
            path.display()
        );
        Ok(RegistryLock { file, store })
    }

    fn ensure_registry_directory(&self, store: &File) -> Result<File> {
        match sys::make_directory_at(store, REGISTRY_DIRECTORY, 0o777) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "create workspace registry {}",
                        self.store_root.join(REGISTRY_DIRECTORY).display()
                    )
                });
            }
        }
        self.registry_directory(store)
    }

    fn registry_directory(&self, store: &File) -> Result<File> {
        sys::open_directory_at(store, REGISTRY_DIRECTORY).with_context(|| {
            format!(
                "open workspace registry directory {}",
                self.store_root.join(REGISTRY_DIRECTORY).display()
            )
        })
    }
}

struct RegistryLock {
    file: File,
    store: File,
}

impl Drop for RegistryLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

struct TemporaryPin<'a> {
    directory: &'a File,
    name: String,
    file: File,
    pending: bool,
}

impl<'a> TemporaryPin<'a> {
    fn create(directory: &'a File) -> io::Result<Self> {
        let name = format!("{PIN_TEMP_PREFIX}{}{PIN_TEMP_SUFFIX}", Uuid::new_v4());
        let file = sys::open_file_at(
            directory,
            &name,
            sys::OpenFile {
                read: false,
                write: true,
                append: false,
                creation: sys::Creation::New,
                mode: 0o600,
            },
        )?;
        Ok(Self {
            directory,
            name,
            file,
            pending: true,
        })
    }

    fn publish(
        mut self,
        store: &File,
        destination: &str,
        previous: Option<&File>,
    ) -> io::Result<()> {
        // Borrow the file field independently from the cleanup flag. Keep the
        // renamed inode alive through the entire durability phase.
        let barrier = PublicationBarrier::new("client.workspace-pin.publish", &self.file)?;
        barrier.check_directory(self.directory)?;
        barrier.check_directory(store)?;
        self.rename(destination, previous)?;
        self.pending = false;
        barrier.mutated();
        WorkspaceRegistry::settle_pin(barrier, store, self.directory)
    }

    fn rename(&self, destination: &str, previous: Option<&File>) -> io::Result<()> {
        let mode = if let Some(previous) = previous {
            if !named_file_is_current(self.directory, destination, previous)? {
                return Err(io::Error::other("workspace pin changed before publication"));
            }
            sys::Rename::Replace
        } else {
            sys::Rename::NoReplace
        };
        if !named_file_is_current(self.directory, &self.name, &self.file)? {
            return Err(io::Error::other("workspace pin temporary file changed"));
        }
        sys::rename_at(
            self.directory,
            &self.name,
            self.directory,
            destination,
            mode,
        )
    }
}

impl Drop for TemporaryPin<'_> {
    fn drop(&mut self) {
        if self.pending
            && named_file_is_current(self.directory, &self.name, &self.file).unwrap_or(false)
        {
            let _ = sys::remove_file_at(self.directory, &self.name);
        }
    }
}

// POSIX cannot condition rename or unlink on the entry's inode. Reject visible
// substitutions; even a concurrent name change cannot redirect the operation
// outside the held directory. The registry lock serializes cooperating writers.
fn named_file_is_current(directory: &File, name: &str, file: &File) -> io::Result<bool> {
    let current = match sys::open_file_at(directory, name, sys::OpenFile::READ) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    sys::matches_file_identity(&current, &file.metadata()?)
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn workspace_identity_matches(path: &Path, expected: &WorkspacePin) -> Result<bool> {
    let workspace = match WorkspaceMetadata::read(path) {
        Ok(workspace) => workspace,
        Err(error) if is_not_found(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(workspace.workspace_id == expected.workspace_id
        && workspace.registration_token == expected.registration_token)
}

fn document_name(workspace_id: Uuid) -> String {
    format!("{workspace_id}{PIN_EXTENSION}")
}

fn workspace_id_from_name(name: &str) -> Result<Uuid> {
    let stem = name
        .strip_suffix(PIN_EXTENSION)
        .with_context(|| format!("workspace registry entry does not end in {PIN_EXTENSION}"))?;
    let workspace_id =
        Uuid::parse_str(stem).context("workspace registry entry is not named by a UUID")?;
    ensure!(
        !workspace_id.is_nil(),
        "workspace registry entry has a nil identity"
    );
    ensure!(
        document_name(workspace_id) == name,
        "workspace registry filename is not canonical: {name}"
    );
    Ok(workspace_id)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn digest(byte: u8) -> [u8; 32] {
        [byte; 32]
    }
    fn view(byte: u8) -> ViewId {
        ViewId::from_digest(digest(byte))
    }
    fn tree(byte: u8) -> TreeId {
        TreeId::from_digest(digest(byte))
    }
    fn envelope(byte: u8) -> RepositoryEnvelopeId {
        RepositoryEnvelopeId::from_digest(digest(byte))
    }

    fn pin(store_id: Uuid, workspace_id: Uuid, byte: u8) -> WorkspacePin {
        WorkspacePin::new(
            store_id,
            workspace_id,
            Uuid::now_v7(),
            PathBuf::from(format!("/workspace/{workspace_id}")),
            StableWorkspaceRoots {
                basis: view(byte),
                observed_label_binding: view(byte),
                selected_frontier: Some(view(byte + 1)),
                selected_change: None,
                materialized: Some(MaterializationRoots {
                    repository_head: RepositoryRoot {
                        generation: 1,
                        envelope: envelope(byte),
                    },
                    view: view(byte + 1),
                    tree: tree(byte),
                }),
            },
        )
    }

    fn registry() -> (tempfile::TempDir, WorkspaceRegistry, Uuid) {
        let root = tempfile::tempdir().unwrap();
        let store_id = Uuid::now_v7();
        let registry = WorkspaceRegistry::new(root.path(), store_id).unwrap();
        (root, registry, store_id)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn registry_publication_retries_directory_and_device_failures() {
        use wheat_store::publication_fault::capture;

        let dir_sync = if cfg!(target_os = "macos") {
            "durability.fsync"
        } else {
            "durability.directory-sync"
        };
        let expected = [dir_sync, dir_sync, "durability.device-flush"];
        for cut in 0..expected.len() {
            let (_root, registry, store) = registry();
            let pin = pin(store, Uuid::now_v7(), 1);
            let (published, sites) = capture(Some(cut), || registry.publish(&pin));
            published.unwrap_err();
            assert_eq!(sites, expected[..=cut]);
            assert_eq!(registry.read(pin.workspace_id).unwrap(), pin);
            let (replayed, sites) = capture(None, || registry.publish(&pin));
            replayed.unwrap();
            assert_eq!(sites, expected);
        }
        for cut in 0..2 {
            let (_root, registry, store) = registry();
            let pin = pin(store, Uuid::now_v7(), 1);
            registry.publish(&pin).unwrap();
            let remove = || registry.remove(pin.workspace_id, pin.registration_token);
            let (result, sites) = capture(Some(cut), remove);
            result.unwrap_err();
            assert_eq!(sites, [dir_sync, "durability.device-flush"][..=cut]);
            assert!(
                remove().is_err(),
                "absence is not an authenticated removal receipt"
            );
        }
    }

    #[test]
    fn round_trip_and_atomic_replacement() {
        let (_root, registry, store_id) = registry();
        let workspace_id = Uuid::now_v7();
        let first = pin(store_id, workspace_id, 1);
        registry.publish(&first).unwrap();
        assert_eq!(registry.read(workspace_id).unwrap(), first);

        let mut replacement = pin(store_id, workspace_id, 7);
        replacement.registration_token = first.registration_token;
        replacement.workspace_path.clone_from(&first.workspace_path);
        registry.publish(&replacement).unwrap();
        assert_eq!(registry.read(workspace_id).unwrap(), replacement);
        assert_eq!(registry.enumerate().unwrap(), vec![replacement]);
    }

    #[test]
    #[cfg(unix)]
    fn publishing_an_unchanged_pin_leaves_the_document_alone() {
        use std::os::unix::fs::MetadataExt;

        let (root, registry, store_id) = registry();
        let workspace_id = Uuid::now_v7();
        let first = pin(store_id, workspace_id, 1);
        registry.publish(&first).unwrap();
        let path = root
            .path()
            .join(REGISTRY_DIRECTORY)
            .join(document_name(workspace_id));
        // A replacement is a new file renamed into place, so it has a new inode.
        let inode = fs::metadata(&path).unwrap().ino();

        registry.publish(&first).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);

        let mut changed = pin(store_id, workspace_id, 7);
        changed.registration_token = first.registration_token;
        changed.workspace_path.clone_from(&first.workspace_path);
        registry.publish(&changed).unwrap();
        assert_ne!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(registry.read(workspace_id).unwrap(), changed);
    }

    #[test]
    fn rejects_oversize_corrupt_and_mismatched_documents() {
        let (root, registry, store_id) = registry();
        let workspace_id = Uuid::now_v7();
        registry.publish(&pin(store_id, workspace_id, 1)).unwrap();
        let path = root
            .path()
            .join(REGISTRY_DIRECTORY)
            .join(document_name(workspace_id));

        fs::write(&path, vec![b'x'; MAX_DOCUMENT_BYTES as usize + 1]).unwrap();
        assert!(
            registry
                .read(workspace_id)
                .unwrap_err()
                .to_string()
                .contains("byte limit")
        );
        fs::write(&path, b"not a workspace pin").unwrap();
        assert!(registry.read(workspace_id).is_err());
        let mut trailing = pin(store_id, workspace_id, 1).encode().unwrap();
        trailing.push(0);
        fs::write(&path, trailing).unwrap();
        assert!(registry.read(workspace_id).is_err());

        let other_id = Uuid::now_v7();
        let bytes = pin(store_id, other_id, 2).encode().unwrap();
        fs::write(&path, bytes).unwrap();
        assert!(
            registry
                .read(workspace_id)
                .unwrap_err()
                .to_string()
                .contains("filename identity")
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_lock_document_and_registry_directory() {
        use std::os::unix::fs::symlink;

        let (root, registry, store_id) = registry();
        let target = root.path().join("target");
        fs::write(&target, b"untouched").unwrap();
        symlink(&target, root.path().join(REGISTRY_LOCK)).unwrap();
        assert!(registry.publish(&pin(store_id, Uuid::now_v7(), 1)).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"untouched");

        fs::remove_file(root.path().join(REGISTRY_LOCK)).unwrap();
        let workspace_id = Uuid::now_v7();
        registry.publish(&pin(store_id, workspace_id, 2)).unwrap();
        let path = root
            .path()
            .join(REGISTRY_DIRECTORY)
            .join(document_name(workspace_id));
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        assert!(registry.read(workspace_id).is_err());

        fs::remove_dir_all(root.path().join(REGISTRY_DIRECTORY)).unwrap();
        symlink(root.path(), root.path().join(REGISTRY_DIRECTORY)).unwrap();
        assert!(registry.enumerate().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn publish_refuses_a_symlink_store_root_without_creating_registry_entries() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let real_store = root.path().join("store");
        let alias = root.path().join("alias");
        fs::create_dir(&real_store).unwrap();
        symlink(&real_store, &alias).unwrap();
        let store_id = Uuid::now_v7();
        let registry = WorkspaceRegistry::new(alias, store_id).unwrap();

        assert!(registry.publish(&pin(store_id, Uuid::now_v7(), 1)).is_err());
        assert_eq!(fs::read_dir(real_store).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn publish_refuses_a_hard_linked_lock_before_provisioning() {
        let (root, registry, store_id) = registry();
        let unrelated = root.path().join("unrelated");
        fs::write(&unrelated, b"untouched").unwrap();
        fs::hard_link(&unrelated, root.path().join(REGISTRY_LOCK)).unwrap();

        let error = registry
            .publish(&pin(store_id, Uuid::now_v7(), 1))
            .unwrap_err();
        assert!(error.to_string().contains("regular file with one link"));
        assert!(!root.path().join(REGISTRY_DIRECTORY).exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"untouched");
    }

    #[cfg(unix)]
    #[test]
    fn publish_refuses_to_replace_a_dangling_pin_symlink() {
        use std::os::unix::fs::symlink;

        let (root, registry, store_id) = registry();
        let directory = root.path().join(REGISTRY_DIRECTORY);
        fs::create_dir(&directory).unwrap();
        let workspace_id = Uuid::now_v7();
        let path = directory.join(document_name(workspace_id));
        symlink("missing", &path).unwrap();

        assert!(registry.publish(&pin(store_id, workspace_id, 1)).is_err());
        assert_eq!(fs::read_link(path).unwrap(), Path::new("missing"));
    }

    #[test]
    fn registry_provisioning_uses_the_store_that_owns_the_lock() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join("store");
        let moved = root.path().join("moved");
        fs::create_dir(&store).unwrap();
        let registry = WorkspaceRegistry::new(&store, Uuid::now_v7()).unwrap();
        let lock = registry.lock().unwrap();
        fs::rename(&store, &moved).unwrap();
        fs::create_dir(&store).unwrap();

        registry.ensure_registry_directory(&lock.store).unwrap();
        assert!(moved.join(REGISTRY_LOCK).is_file());
        assert!(moved.join(REGISTRY_DIRECTORY).is_dir());
        assert_eq!(fs::read_dir(store).unwrap().count(), 0);
    }

    #[test]
    fn publishing_and_removing_pins_stay_in_the_held_registry() {
        let (root, registry, store_id) = registry();
        let first = pin(store_id, Uuid::now_v7(), 1);
        registry.publish(&first).unwrap();
        let lock = registry.lock().unwrap();
        let directory = registry.registry_directory(&lock.store).unwrap();
        let path = root.path().join(REGISTRY_DIRECTORY);
        let moved = root.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        fs::create_dir(&path).unwrap();
        let name = document_name(first.workspace_id);
        fs::write(path.join(&name), b"replacement directory").unwrap();

        let mut changed = first.clone();
        changed.stable.basis = view(9);
        registry
            .publish_pin(&lock.store, &directory, &changed)
            .unwrap();
        assert_eq!(
            fs::read(moved.join(&name)).unwrap(),
            changed.encode().unwrap()
        );
        assert!(
            registry
                .remove_pin(&directory, first.workspace_id, Uuid::now_v7())
                .is_err()
        );
        assert!(moved.join(&name).is_file());
        registry
            .remove_pin(&directory, first.workspace_id, first.registration_token)
            .unwrap();
        assert_eq!(fs::read_dir(moved).unwrap().count(), 0);
        assert_eq!(
            fs::read(path.join(&name)).unwrap(),
            b"replacement directory"
        );
    }

    #[test]
    fn failed_pin_persist_cleans_only_the_temporary_in_its_held_registry() {
        let (root, registry, _) = registry();
        let lock = registry.lock().unwrap();
        let directory = registry.ensure_registry_directory(&lock.store).unwrap();
        let temporary = TemporaryPin::create(&directory).unwrap();
        let path = root.path().join(REGISTRY_DIRECTORY);
        let moved = root.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        fs::create_dir(&path).unwrap();
        let name = temporary.name.clone();
        fs::write(path.join(&name), b"replacement temporary").unwrap();
        let destination = document_name(Uuid::now_v7());
        fs::write(moved.join(&destination), b"already published").unwrap();

        assert_eq!(
            temporary
                .publish(&lock.store, &destination, None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(!moved.join(&name).exists());
        assert_eq!(
            fs::read(moved.join(destination)).unwrap(),
            b"already published"
        );
        assert_eq!(fs::read(path.join(name)).unwrap(), b"replacement temporary");
    }

    #[test]
    fn pin_persist_refuses_a_replaced_temporary_without_removing_it() {
        let (root, registry, _) = registry();
        let lock = registry.lock().unwrap();
        let directory = registry.ensure_registry_directory(&lock.store).unwrap();
        let temporary = TemporaryPin::create(&directory).unwrap();
        let path = root.path().join(REGISTRY_DIRECTORY);
        let name = path.join(&temporary.name);
        fs::remove_file(&name).unwrap();
        fs::write(&name, b"replacement temporary").unwrap();
        let destination = document_name(Uuid::now_v7());

        let error = temporary
            .publish(&lock.store, &destination, None)
            .unwrap_err();
        assert!(error.to_string().contains("temporary file changed"));
        assert!(!path.join(destination).exists());
        assert_eq!(fs::read(name).unwrap(), b"replacement temporary");
    }

    #[test]
    fn enumeration_is_deterministic_and_strictly_bounded() {
        let (root, registry, store_id) = registry();
        let mut ids = vec![Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
        for (index, id) in ids.iter().rev().enumerate() {
            registry
                .publish(&pin(store_id, *id, index as u8 + 1))
                .unwrap();
        }
        ids.sort_unstable();
        assert_eq!(
            registry
                .enumerate()
                .unwrap()
                .iter()
                .map(|pin| pin.workspace_id)
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(registry.root_set().unwrap().repository_envelopes.len(), 3);

        fs::write(
            root.path().join(REGISTRY_DIRECTORY).join("unexpected"),
            b"x",
        )
        .unwrap();
        assert!(registry.enumerate().is_err());
    }

    #[test]
    fn pending_roots_round_trip_and_only_pin_names_are_entries() {
        let (root, registry, store_id) = registry();
        let workspace_id = Uuid::now_v7();
        let mut first = pin(store_id, workspace_id, 1);
        first.stable.selected_change = Some(ChangeId::new());
        first.pending_materialization = Some(MaterializationRoots {
            repository_head: RepositoryRoot {
                generation: 2,
                envelope: envelope(3),
            },
            view: view(4),
            tree: tree(5),
        });
        first.pending_repository_cas = Some(PendingRepositoryCasRoots {
            expected_head: RepositoryRoot {
                generation: 2,
                envelope: envelope(3),
            },
            proposed_head: RepositoryRoot {
                generation: 3,
                envelope: envelope(6),
            },
            resulting_frontier: view(7),
        });
        registry.publish(&first).unwrap();
        assert_eq!(registry.read(workspace_id).unwrap(), first);
        assert_eq!(
            document_name(workspace_id),
            format!("{workspace_id}{PIN_EXTENSION}")
        );

        fs::write(
            root.path()
                .join(REGISTRY_DIRECTORY)
                .join(format!("{}.json", Uuid::now_v7())),
            b"{}",
        )
        .unwrap();
        assert!(
            registry
                .enumerate()
                .unwrap_err()
                .to_string()
                .contains("does not end in .pin")
        );
    }

    #[test]
    fn enumeration_rejects_more_than_the_entry_bound() {
        let (root, registry, _store_id) = registry();
        let directory = root.path().join(REGISTRY_DIRECTORY);
        fs::create_dir(&directory).unwrap();
        for index in 0..=MAX_REGISTRY_ENTRIES {
            File::create(directory.join(format!(".workspace-pin-{index}.tmp"))).unwrap();
        }
        assert!(
            registry
                .enumerate()
                .unwrap_err()
                .to_string()
                .contains("entry limit")
        );
    }

    #[test]
    fn root_union_includes_stable_and_both_pending_sides() {
        let store_id = Uuid::now_v7();
        let mut pin = pin(store_id, Uuid::now_v7(), 1);
        pin.pending_materialization = Some(MaterializationRoots {
            repository_head: RepositoryRoot {
                generation: 2,
                envelope: envelope(3),
            },
            view: view(4),
            tree: tree(5),
        });
        pin.pending_repository_cas = Some(PendingRepositoryCasRoots {
            expected_head: RepositoryRoot {
                generation: 2,
                envelope: envelope(3),
            },
            proposed_head: RepositoryRoot {
                generation: 3,
                envelope: envelope(6),
            },
            resulting_frontier: view(7),
        });
        let roots = pin.roots();
        assert_eq!(
            roots.repository_envelopes,
            BTreeSet::from([envelope(1), envelope(3), envelope(6)])
        );
        assert_eq!(
            roots.views,
            BTreeSet::from([view(1), view(2), view(4), view(7)])
        );
        assert_eq!(roots.trees, BTreeSet::from([tree(1), tree(5)]));
    }
}
