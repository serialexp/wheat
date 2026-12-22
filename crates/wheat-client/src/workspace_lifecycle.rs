use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use wheat_store::PublicationBarrier;

use crate::{
    discovery::{canonical_store_path, discover_workspace},
    materialization::WorkspaceLock,
    outcome::{CliFailure, Success},
    remote_config::RemoteConfig,
    sys::{self, EntryKind},
    workspace_metadata::{
        StoreMetadata, WORKSPACE_METADATA_FILE, WORKSPACE_STORE_DIR, WorkspaceMetadata,
    },
    workspace_registry::WorkspaceRegistry,
};

// Remove transaction debris and caches before detaching the metadata. Keep the
// lock name until last so ordinary Wheat callers cannot enter during cleanup.
const TRANSACTIONS: &str = "materialization-transactions";
const OWNED_CONTROL_ENTRIES: &[&str] = &[
    TRANSACTIONS,
    "materialization.json",
    WORKSPACE_METADATA_FILE,
    "workspace.lock",
];

/// A repository `init` created.
pub struct Initialized {
    pub store_root: std::path::PathBuf,
    /// The view the workspace materialized: the empty base.
    pub view: wheat_core::ViewId,
    pub materialized_root: std::path::PathBuf,
}

/// Where a new workspace's new store goes.
#[derive(Clone, Copy, Debug)]
pub enum StoreLocation<'a> {
    /// Exactly this directory.
    Explicit(&'a Path),
    /// A new directory under the store home (`WHEAT_STORE_HOME`).
    Home,
    /// The workspace's own `.wheat/store`, so the workspace directory holds everything,
    /// as a CI job that can keep only its checkout needs.
    InWorkspace,
}

/// The place picked for a new workspace's new store. Dropped before [`Self::keep`], it
/// undoes what [`Self::place`] and [`Self::create`] made, so a failed `init` or `clone`
/// leaves no store behind and can be run again: the store directory it created goes,
/// and an in-workspace store's `.wheat` directory with it.
pub struct NewStore {
    root: PathBuf,
    /// The `.wheat` directory made to hold an in-workspace store.
    made_control: Option<OwnedDirectory>,
    /// The private store held until the initial operation finishes.
    made_root: Option<OwnedDirectory>,
}

struct OwnedDirectory {
    parent: fs::File,
    name: std::ffi::OsString,
    directory: fs::File,
}

impl OwnedDirectory {
    fn create(parent: fs::File, name: &std::ffi::OsStr) -> std::io::Result<Self> {
        let directory = sys::make_owned_directory_at(&parent, name, 0o755)?;
        Ok(Self {
            parent,
            name: name.to_owned(),
            directory,
        })
    }

    fn remove(self) -> std::io::Result<()> {
        wheat_store::remove_staged_directory(&self.parent, &self.name, &self.directory)
    }
}

impl NewStore {
    /// The root for a new store at `location`, for a workspace at `workspace_root`
    /// that is fresh ([`ensure_fresh_workspace`]). For [`StoreLocation::InWorkspace`]
    /// this creates the workspace directory and its `.wheat` directory.
    pub fn place(workspace_root: &Path, location: StoreLocation<'_>) -> Result<Self> {
        Ok(match location {
            StoreLocation::Explicit(store) => Self {
                root: store.to_path_buf(),
                made_control: None,
                made_root: None,
            },
            StoreLocation::Home => Self {
                root: crate::discovery::allocate_store_root()?,
                made_control: None,
                made_root: None,
            },
            StoreLocation::InWorkspace => {
                initialize_workspace_directory(workspace_root)?;
                let control = workspace_root.join(".wheat");
                let owned =
                    OwnedDirectory::create(sys::open_directory(workspace_root)?, ".wheat".as_ref())
                        .with_context(|| {
                            format!("create workspace control directory {}", control.display())
                        })?;
                Self {
                    root: control.join(WORKSPACE_STORE_DIR),
                    made_control: Some(owned),
                    made_root: None,
                }
            }
        })
    }

    /// Verify the caller-owned destination before handing it to path-only
    /// store backends. Their subsequent calls require a cooperative namespace.
    pub fn verified_root(&self) -> Result<&Path> {
        let directory = self.root_directory()?;
        if let Some(control) = &self.made_control {
            let path = self
                .root
                .parent()
                .context("embedded store has no control directory")?;
            sys::verified_path::verify_directory(&control.directory, path)?;
        }
        sys::verified_path::verify_directory(directory, &self.root)?;
        Ok(&self.root)
    }

    fn root_directory(&self) -> Result<&fs::File> {
        self.made_root
            .as_ref()
            .map(|owned| &owned.directory)
            .context("new store was not created")
    }

    /// Create the identity record in the directory owned by this setup.
    pub fn create_metadata(&self) -> Result<StoreMetadata> {
        let owned = self
            .made_root
            .as_ref()
            .context("new store was not created")?;
        StoreMetadata::create_in(&owned.directory, Some(&owned.parent))
            .with_context(|| format!("create store metadata in {}", self.root.display()))
    }

    /// Write the remote binding to the same owned directory as the identity.
    pub fn write_remote_config(&self, config: &RemoteConfig) -> Result<()> {
        config
            .write_in(self.root_directory()?)
            .with_context(|| format!("write remote config in {}", self.root.display()))
    }

    /// Creates the store's empty directory, refusing one that already exists, which
    /// then belongs to this store until [`Self::keep`].
    pub fn create(&mut self) -> Result<()> {
        let name = self
            .root
            .file_name()
            .context("store path has no directory name")?;
        let parent = match &self.made_control {
            Some(control) => control.directory.try_clone()?,
            None => {
                let parent = self
                    .root
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty());
                sys::open_directory(parent.unwrap_or_else(|| Path::new(".")))?
            }
        };
        match OwnedDirectory::create(parent, name) {
            Ok(owned) => {
                self.made_root = Some(owned);
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(CliFailure::invalid(format!(
                    "Wheat store destination already exists: {}",
                    self.root.display()
                )))
            }
            Err(error) => {
                Err(error).with_context(|| format!("create Wheat store {}", self.root.display()))
            }
        }
    }

    /// The workspace was made: keep the store.
    pub fn keep(mut self) -> PathBuf {
        self.made_control = None;
        self.made_root = None;
        std::mem::take(&mut self.root)
    }
}

impl Drop for NewStore {
    fn drop(&mut self) {
        if let Some(root) = self.made_root.take()
            && let Err(error) = root.remove()
        {
            // The root may have been replaced under an in-workspace control
            // directory. Never fall back to removing it via that directory.
            tracing::warn!(%error, root = %self.root.display(), "left failed store initialization in place");
            return;
        }
        if let Some(control) = self.made_control.take()
            && let Err(error) = control.remove()
        {
            tracing::warn!(%error, root = %self.root.display(), "left failed workspace initialization in place");
        }
    }
}

/// Creates a store at `location` and a workspace on its `main` label at
/// `workspace_root`, which must not be a workspace yet.
pub fn init(workspace_root: &Path, location: StoreLocation<'_>) -> Result<Initialized> {
    ensure_fresh_workspace(workspace_root)?;
    let mut store = NewStore::place(workspace_root, location)?;
    store.create()?;
    let initialized = init_at(workspace_root, &store)?;
    store.keep();
    Ok(initialized)
}

fn init_at(workspace_root: &Path, new_store: &NewStore) -> Result<Initialized> {
    let store_root = new_store.verified_root()?.to_path_buf();
    crate::local::initialize(&store_root)?;
    let store = new_store.create_metadata()?;
    let canonical_store = canonical_store_path(new_store.verified_root()?)?;
    let repository = crate::local::open(&store_root)?;
    let resolved = crate::local::runtime()?.block_on(crate::frontier_service::resolve(
        &repository,
        "main",
        None,
    ))?;
    drop(repository);
    initialize_workspace_directory(workspace_root)?;
    let workspace = WorkspaceMetadata::new(
        canonical_store,
        store.store_id,
        Some("main".into()),
        resolved.basis,
        resolved.selected_frontier,
    );
    crate::workspace_registry_service::reconcile(workspace_root, &store_root, &workspace)?;
    workspace.initialize(workspace_root)?;
    // A new repository is empty, so there is never a `.git` path to ask about.
    let (view, materialized_root) = crate::materialization::materialize_resolved(
        workspace_root,
        Some(&store_root),
        Some("main".into()),
        resolved,
        crate::dot_git::DotGitGate::Refuse,
    )?;
    Ok(Initialized {
        store_root,
        view,
        materialized_root,
    })
}

/// A workspace registered with the store.
#[derive(Clone, Debug)]
pub struct WorkspaceEntry {
    pub workspace_id: uuid::Uuid,
    pub path: std::path::PathBuf,
    /// The workspace `--workspace` resolved to.
    pub current: bool,
    /// `attached`, `missing`, `inaccessible` or `identity_mismatch`.
    pub status: &'static str,
    pub effective_view: wheat_core::ViewId,
}

/// The workspaces registered with the store.
pub fn entries(workspace: &Path, explicit_store: Option<&Path>) -> Result<Vec<WorkspaceEntry>> {
    let current = discover_workspace(workspace).ok();
    let store_root = if let Some(store) = explicit_store {
        canonical_store_path(store)?
    } else {
        current
            .as_ref()
            .map(|context| context.store_root.clone())
            .context("workspace list requires a discoverable workspace or --store")?
    };
    let store = StoreMetadata::read(&store_root)?;
    let local = crate::local::open(&store_root)?;
    let _operation = crate::rewrite_transaction::StoreOperationGuard::acquire(&store_root, &local)?;
    let registry = WorkspaceRegistry::new(&store_root, store.store_id)?;
    let pins = registry.enumerate()?;
    let current_id = current.as_ref().and_then(|context| {
        (context.store_root == store_root).then_some(context.workspace.workspace_id)
    });

    Ok(pins
        .into_iter()
        .map(|pin| WorkspaceEntry {
            workspace_id: pin.workspace_id,
            status: workspace_status(&pin.workspace_path, &pin),
            current: current_id == Some(pin.workspace_id),
            effective_view: pin.stable.selected_frontier.unwrap_or(pin.stable.basis),
            path: pin.workspace_path,
        })
        .collect())
}

pub fn list(workspace: &Path, explicit_store: Option<&Path>) -> Result<Success> {
    let entries = entries(workspace, explicit_store)?;
    let mut rows = Vec::with_capacity(entries.len());
    let mut human = String::new();
    for entry in entries {
        writeln!(
            human,
            "{}{}\t{}\t{}",
            if entry.current { "* " } else { "  " },
            entry.workspace_id,
            entry.path.display(),
            entry.status
        )?;
        rows.push(json!({
            "workspace_id": entry.workspace_id.to_string(),
            "path": entry.path,
            "current": entry.current,
            "status": entry.status,
            "effective_view": entry.effective_view.to_string(),
        }));
    }
    Success::new("workspace.list", json!({ "workspaces": rows }), human)
}

fn workspace_status(path: &Path, pin: &crate::workspace_registry::WorkspacePin) -> &'static str {
    if !path.exists() {
        return "missing";
    }
    let control = path.join(".wheat");
    match fs::symlink_metadata(&control) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return "identity_mismatch";
        }
        Ok(_) => {}
        Err(_) => return "inaccessible",
    }
    match WorkspaceMetadata::read(path) {
        Ok(metadata)
            if metadata.workspace_id == pin.workspace_id
                && metadata.registration_token == pin.registration_token
                && metadata.store.store_id == pin.store_id =>
        {
            "attached"
        }
        Ok(_) => "identity_mismatch",
        Err(_) => "inaccessible",
    }
}

pub fn unregister(workspace: &Path, explicit_store: Option<&Path>) -> Result<Success> {
    let context = discover_workspace(workspace)?;
    if let Some(store) = explicit_store {
        ensure!(
            canonical_store_path(store)? == context.store_root,
            "explicit Wheat store does not match the discovered workspace link"
        );
    }
    let local = crate::local::open(&context.store_root)?;
    let _operation =
        crate::rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &local)?;
    let lock = WorkspaceLock::acquire(&context.root)?;
    let mut metadata = lock.read_metadata(&context.root)?;
    crate::local::runtime()?.block_on(crate::materialization::recover_locked(
        &context.root,
        &lock,
        &local,
        &mut metadata,
    ))?;
    crate::selection_recovery::recover(&context.root, &lock, &local, &mut metadata)?;
    ensure!(
        metadata.workspace_id == context.workspace.workspace_id
            && metadata.registration_token == context.workspace.registration_token
            && metadata.store.store_id == context.workspace.store.store_id,
        "workspace identity changed before unregister"
    );
    if sys::entry_kind_at(lock.control(), WORKSPACE_STORE_DIR)?.is_some() {
        return Err(CliFailure::invalid(format!(
            "this workspace keeps its own store in .wheat/{WORKSPACE_STORE_DIR}, which \
             unregistering would delete with the workspace's control directory; delete the \
             workspace directory {} instead",
            context.root.display()
        )));
    }
    let registry = WorkspaceRegistry::new(&context.store_root, metadata.store.store_id)?;
    let pin = registry.read(metadata.workspace_id)?;
    ensure!(
        pin.registration_token == metadata.registration_token,
        "workspace registration token does not match the store registry"
    );
    ensure!(
        pin.pending_materialization.is_none() && pin.pending_repository_cas.is_none(),
        "workspace has an unresolved operation; run a workspace command to recover it first"
    );
    ensure_control_directory_owned(lock.control())?;

    // Remove the authenticated local attachment first. A crash before pin removal leaks a
    // conservative stale pin, which is safe; the inverse ordering could leave a live workspace
    // unpinned and let a future collector reclaim its selected history.
    remove_control_directory(lock.root(), lock.control())?;
    registry.remove(metadata.workspace_id, metadata.registration_token)?;

    Success::new(
        "workspace.unregister",
        json!({
            "workspace_id": metadata.workspace_id.to_string(),
            "path": context.root,
        }),
        format!(
            "detached Wheat workspace {}; materialized files were preserved\n",
            context.root.display()
        ),
    )
}

fn ensure_control_directory_owned(control: &fs::File) -> Result<()> {
    for name in sys::read_open_directory(control)? {
        let name = name?.into_string().map_err(|_| {
            anyhow::anyhow!("workspace control directory contains a non-UTF-8 name")
        })?;
        if !OWNED_CONTROL_ENTRIES.contains(&name.as_str())
            && !crate::stat_cache::is_cache_entry(&name)
        {
            bail!("workspace control directory contains unknown entry {name}");
        }
        let kind = sys::entry_kind_at(control, &name)?
            .with_context(|| format!("workspace control entry {name} disappeared"))?;
        ensure!(
            kind != EntryKind::Symlink,
            "workspace control entry {name} is a symlink"
        );
        if name == TRANSACTIONS {
            ensure!(
                kind == EntryKind::Directory,
                "materialization transaction path is not a directory"
            );
            let transactions = sys::open_directory_at(control, &name)?;
            ensure!(
                sys::read_open_directory(&transactions)?.next().is_none(),
                "workspace has materialization transaction debris; recover it before unregistering"
            );
        } else {
            ensure!(
                kind == EntryKind::Regular,
                "workspace control entry {name} is not a file"
            );
        }
    }
    Ok(())
}

fn remove_control_directory(root: &fs::File, control: &fs::File) -> Result<()> {
    let verify = || -> Result<()> {
        let current = sys::open_directory_at(root, ".wheat")?;
        ensure!(
            sys::same_file(&current.metadata()?, &control.metadata()?),
            "workspace control directory changed during unregister"
        );
        Ok(())
    };
    verify()?;
    let witness = sys::open_file_at(control, WORKSPACE_METADATA_FILE, sys::OpenFile::READ)?;
    let barrier = PublicationBarrier::new("client.workspace.detach", &witness)?;
    barrier.check_directory(root)?;
    barrier.check_directory(control)?;
    for name in crate::stat_cache::cache_entries() {
        unlink_control_entry(control, name, false)?;
    }
    for &name in OWNED_CONTROL_ENTRIES {
        unlink_control_entry(control, name, name == TRANSACTIONS)?;
    }
    // POSIX unlinkat cannot consume an open directory directly. Check the
    // final name in the held parent; the workspace lock excludes other Wheat
    // writers, not an unrelated process racing this final name lookup.
    verify()?;
    // Keep the metadata inode open across unlink. Until the local namespace
    // barrier completes, the caller must leave the independently stored pin.
    barrier.mutated();
    barrier.sync_directory(control)?;
    sys::remove_directory_at(root, ".wheat")?;
    barrier.sync_directory(root)?;
    barrier.finish()?.acknowledge();
    Ok(())
}

fn unlink_control_entry(control: &fs::File, name: &str, directory: bool) -> Result<()> {
    let result = if directory {
        sys::remove_directory_at(control, name)
    } else {
        sys::remove_file_at(control, name)
    };
    match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Refuses a destination that already holds files.
pub fn ensure_fresh_workspace(root: &Path) -> Result<()> {
    if root.exists() && root.read_dir()?.next().is_some() {
        return Err(CliFailure::invalid(format!(
            "Wheat workspace destination is not empty: {}",
            root.display()
        )));
    }
    Ok(())
}

/// Creates the workspace directory when it doesn't exist yet.
pub fn initialize_workspace_directory(root: &Path) -> Result<()> {
    if !root.exists() {
        std::fs::create_dir_all(root)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn creating_store_metadata_flushes_the_enclosing_link() {
        use wheat_store::publication_fault::capture;

        let tmp = tempfile::tempdir().unwrap();
        let store_root = tmp.path().join("store");
        let mut store = NewStore::place(tmp.path(), StoreLocation::Explicit(&store_root)).unwrap();
        store.create().unwrap();
        let dir_sync = if cfg!(target_os = "macos") {
            "durability.fsync"
        } else {
            "durability.directory-sync"
        };
        // Cut at the second directory sync: after name visibility but before
        // terminal device flush may acknowledge the enclosing store link.
        let (result, sites) = capture(Some(4), || store.create_metadata());
        assert_eq!(sites[3..], [dir_sync, dir_sync]);
        assert!(result.is_err());
        assert!(StoreMetadata::read(&store_root).is_ok());
        assert!(
            store.create_metadata().is_err(),
            "a failed install cannot replace visible identity"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn detachment_reports_a_failed_terminal_barrier_after_removing_control() {
        use wheat_store::publication_fault::capture;

        let dir_sync = if cfg!(target_os = "macos") {
            "durability.fsync"
        } else {
            "durability.directory-sync"
        };
        let expected = [dir_sync, dir_sync, "durability.device-flush"];
        for cut in 0..expected.len() {
            let tmp = tempfile::tempdir().unwrap();
            let root = sys::open_directory(tmp.path()).unwrap();
            fs::create_dir(tmp.path().join(".wheat")).unwrap();
            fs::write(
                tmp.path().join(".wheat").join(WORKSPACE_METADATA_FILE),
                b"metadata",
            )
            .unwrap();
            fs::write(tmp.path().join("payload"), b"keep").unwrap();
            let control = sys::open_directory_at(&root, ".wheat").unwrap();
            let (result, sites) = capture(Some(cut), || remove_control_directory(&root, &control));
            result.unwrap_err();
            assert_eq!(sites, expected[..=cut]);
            assert_eq!(fs::read(tmp.path().join("payload")).unwrap(), b"keep");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unregister_refuses_a_replaced_control_entry_without_touching_either_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let original = tmp.path().join(".wheat");
        let moved = tmp.path().join("original-control");
        fs::create_dir(&original).unwrap();
        fs::write(original.join(WORKSPACE_METADATA_FILE), b"original").unwrap();
        let root = sys::open_directory(tmp.path()).unwrap();
        let control = sys::open_directory_at(&root, ".wheat").unwrap();
        fs::rename(&original, &moved).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join(WORKSPACE_METADATA_FILE), b"replacement").unwrap();
        assert!(remove_control_directory(&root, &control).is_err());
        assert_eq!(
            fs::read(original.join(WORKSPACE_METADATA_FILE)).unwrap(),
            b"replacement"
        );
        assert_eq!(
            fs::read(moved.join(WORKSPACE_METADATA_FILE)).unwrap(),
            b"original"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn setup_writes_metadata_only_in_its_original_store_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        let moved = temporary.path().join("moved-store");
        let mut store = NewStore::place(temporary.path(), StoreLocation::Explicit(&root)).unwrap();
        store.create().unwrap();
        fs::rename(&root, &moved).unwrap();
        fs::create_dir(&root).unwrap();

        let metadata = store.create_metadata().unwrap();
        let head = wheat_store::RepositoryHead {
            generation: 1,
            envelope: wheat_core::RepositoryEnvelopeId::from_digest([1; 32]),
        };
        let remote = RemoteConfig::new("wheat://example.com/Owner/Repo", &head);
        store.write_remote_config(&remote).unwrap();

        assert_eq!(StoreMetadata::read(&moved).unwrap(), metadata);
        assert_eq!(RemoteConfig::read(&moved).unwrap(), Some(remote));
        assert!(fs::read_dir(&root).unwrap().next().is_none());
        assert!(store.verified_root().is_err());
    }

    #[test]
    fn a_new_store_dropped_before_keep_removes_what_it_created() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        let mut store = NewStore::place(temporary.path(), StoreLocation::Explicit(&root)).unwrap();
        store.create().unwrap();
        fs::write(root.join("repository.head"), b"half a clone").unwrap();
        drop(store);
        assert!(!root.exists());
    }

    #[test]
    fn a_new_store_never_removes_a_directory_it_did_not_create() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("someone-elses"), b"keep").unwrap();
        let mut store = NewStore::place(temporary.path(), StoreLocation::Explicit(&root)).unwrap();
        let refused = store.create().unwrap_err();
        assert!(
            refused.to_string().contains("already exists"),
            "{refused:#}"
        );
        drop(store);
        assert_eq!(fs::read(root.join("someone-elses")).unwrap(), b"keep");
    }

    #[test]
    fn a_new_store_drop_does_not_remove_a_replacement_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        let moved = temporary.path().join("moved");
        let mut store = NewStore::place(temporary.path(), StoreLocation::Explicit(&root)).unwrap();
        store.create().unwrap();
        fs::rename(&root, &moved).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("outside"), b"keep").unwrap();
        assert!(store.verified_root().is_err());
        drop(store);
        assert_eq!(fs::read(root.join("outside")).unwrap(), b"keep");
        assert!(moved.is_dir());
    }

    #[test]
    fn a_kept_new_store_stays() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        let mut store = NewStore::place(temporary.path(), StoreLocation::Explicit(&root)).unwrap();
        store.create().unwrap();
        assert_eq!(store.keep(), root);
        assert!(root.is_dir());
    }
}
