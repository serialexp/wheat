//! A server's repositories on disk, grouped in fork networks.
//!
//! ```text
//! <root>/
//!   content/                                every network's content, a packed store
//!   names/<owner>/<repo>                    where the repository is
//!   networks/<network>/
//!     storage/                              the network's objects, a packed store
//!     heads/<repository>/repository.head    each repository's head
//! ```
//!
//! A network is a repository and every fork made from it or from its forks. Its
//! repositories share its store, so a fork copies no objects: it is a head naming
//! its parent's envelope. Content is kept once for every network, in `content/`
//! ([`RepositoriesDirectory::open_content`]; a [`crate::NetworkStore`] pairs it with
//! a network's store). Networks and repositories are named by UUIDs; a name
//! (`names/<owner>/<repo>`, a `RepositoryLocationV1` record) says which network and
//! which head are the repository's.
//!
//! Creating, forking and deleting take the shared name-mutation gate, then hold the name's lock
//! (`names/<owner>/.<repo>.wheat.lock`). A new network is built in a hidden stage
//! beside its name and renamed into `networks/` once complete, and a deleted network
//! or head is renamed to a hidden tombstone beside its name first, so the sweep a
//! [`RepositoryDirectory`] does under its name's lock cleans up after crashes here
//! too. The name is written last when creating and removed last when deleting, so a
//! crash leaves at worst a network or head no name refers to (for network GC, not
//! yet written) or a name whose head is gone, which counts as no repository and is
//! replaced by the next create or fork of that name.
//!
//! Import takes the gate exclusively only for publication, excluding even disjoint
//! mutations in that window. Exact per-name reservations could avoid that tradeoff
//! if the publication window becomes a bottleneck. Lookups never take the gate.

use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use thiserror::Error;
use uuid::Uuid;
use wheat_core::{
    RepositoryLocationRecord, StoreRecordError, decode_repository_location,
    encode_repository_location,
};

use crate::directory_fs::Directory;
use crate::repository_directory::{
    HIDDEN_SUFFIX, MARKER_NAME, NameLock, PendingRepository, TOMBSTONE_INFIX, copy_files,
    hidden_unique, initialize_empty, install_child, is_repository_leftover, list_store_files,
    lock_closed_store, sweep, sync_rename, write_marker,
};
use crate::{
    LocalPublicationStore, ObjectStoreError, PackedObjectStore, PublicationError, PublicationStore,
    RepositoryDirectory, RepositoryDirectoryError, RepositoryFile, RepositoryHead,
};

const CONTENT: &str = "content";
const NAME_MUTATION_LOCK: &str = ".wheat-name-mutations.lock";
pub(crate) const NAMES: &str = "names";
pub(crate) const NETWORKS: &str = "networks";
pub(crate) const HEADS: &str = "heads";
pub(crate) const HEAD_FILE: &str = "repository.head";
/// A name record being written: `.{repo}.wheat-name-{id}.tmp`.
const NAME_INFIX: &str = ".wheat-name-";

#[derive(Debug, Error)]
pub enum RepositoriesDirectoryError {
    #[error("not a repository name: {0:?}")]
    InvalidName(String),
    #[error("there is no repository {0}")]
    Missing(String),
    #[error("repository {0} already exists")]
    Exists(String),
    #[error("a network import in progress is publishing repository names; retry the name mutation")]
    ImportInProgress,
    #[error("a repository name mutation or another import is in progress; retry the import")]
    NameMutationsInProgress,
    #[error("repository location {} is invalid", .0.display())]
    Location(PathBuf, #[source] StoreRecordError),
    #[error("reading the parent repository's head failed")]
    Head(#[from] PublicationError),
    #[error(transparent)]
    Directory(#[from] RepositoryDirectoryError),
    #[error("repositories directory I/O failed")]
    Io(#[from] io::Error),
}

/// A repository [`RepositoriesDirectory`] created: where it is, and its head.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlacedRepository {
    pub location: RepositoryLocationRecord,
    pub head: RepositoryHead,
}

/// A server's repositories; see the module documentation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoriesDirectory {
    root: PathBuf,
}

impl RepositoriesDirectory {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The network `network`'s directory.
    #[must_use]
    pub fn network(&self, network: Uuid) -> NetworkDirectory {
        NetworkDirectory::new(
            self.root
                .join(NETWORKS)
                .join(network.as_simple().to_string()),
        )
    }

    /// The packed store holding every network's content.
    #[must_use]
    pub fn content(&self) -> PathBuf {
        self.root.join(CONTENT)
    }

    /// Opens shared content (existing-only on macOS); on Linux the stock
    /// open still creates it if absent. The store holds its lock until closed.
    pub fn open_content(&self) -> Result<PackedObjectStore, ObjectStoreError> {
        PackedObjectStore::open(self.content())
    }

    /// Creates shared content only for a new repositories directory. Never
    /// substitutes empty storage for a removed store with dependent repositories.
    pub fn initialize_content(&self) -> Result<PackedObjectStore, ObjectStoreError> {
        let root = self.store_directory(false)?;
        for name in [NAMES, NETWORKS, crate::network_import::IMPORTS] {
            if root.contains(OsStr::new(name))? {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "repositories directory already has repository state",
                )
                .into());
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return PackedObjectStore::create_in(
            &crate::PrivateDirectory::from_held(root),
            &self.content(),
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }

    /// Where the repository `name` (`owner/repo`) is, or `None` when there is none.
    pub fn locate(
        &self,
        name: &str,
    ) -> Result<Option<RepositoryLocationRecord>, RepositoriesDirectoryError> {
        let (parent, repo) = self.name_path(name)?;
        let root = match self.store_directory(false) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        match self.open_name_parent(&root, &parent, false) {
            Ok(opened) => self.live_location(&root, &opened, &parent, repo),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Creates the repository `name` in a network of its own, with a first envelope
    /// over an empty tree in which `label` names the base view.
    pub async fn create_empty(
        &self,
        name: &str,
        label: &str,
    ) -> Result<PlacedRepository, RepositoriesDirectoryError> {
        let (parent, repo) = self.name_path(name)?;
        let root = self.store_directory(true)?;
        let _gate = self.name_mutation_gate(&root, false)?;
        let networks = root.provision_child(OsStr::new(NETWORKS))?;
        let lock = NameLock::of(self.open_name_parent(&root, &parent, true)?, &parent, repo)?;
        sweep_name_records(lock.parent(), repo)?;
        if self
            .live_location(&root, lock.parent(), &parent, repo)?
            .is_some()
        {
            return Err(RepositoriesDirectoryError::Exists(name.to_owned()));
        }
        let location = RepositoryLocationRecord {
            network: Uuid::new_v4(),
            repository: Uuid::new_v4(),
        };
        let mut pending = PendingRepository::stage(
            lock,
            repo,
            self.network(location.network).root().to_path_buf(),
            Some(networks),
        )?;
        let stage = NetworkDirectory::new(pending.verified_directory()?.root());
        fs::create_dir_all(stage.head_directory(location.repository))?;
        let head = initialize_empty(
            &stage.storage(),
            &stage.publications(location.repository),
            label,
        )
        .await?;
        pending.sync_stage()?;
        pending.install()?;
        pending.sync_parent()?;
        write_location(pending.parent(), &parent, repo, location)?;
        Ok(PlacedRepository { location, head })
    }

    /// Creates the repository `name` as a fork of `parent`: a new head in `parent`'s
    /// network naming `parent`'s envelope, so it starts with every label `parent`
    /// has. Writes nothing to the network's store.
    pub fn fork(
        &self,
        parent: &str,
        name: &str,
    ) -> Result<PlacedRepository, RepositoriesDirectoryError> {
        let (source_parent, source_repo) = self.name_path(parent)?;
        let (target_parent, target_repo) = self.name_path(name)?;
        if parent == name {
            return Err(RepositoriesDirectoryError::Exists(name.to_owned()));
        }
        let root = self.store_directory(false).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                RepositoriesDirectoryError::Missing(parent.to_owned())
            } else {
                error.into()
            }
        })?;
        let _gate = self
            .name_mutation_gate(&root, false)
            .map_err(|error| match error {
                RepositoriesDirectoryError::Io(io) if io.kind() == io::ErrorKind::NotFound => {
                    RepositoriesDirectoryError::Missing(parent.to_owned())
                }
                error => error,
            })?;
        // Held so `parent` is not deleted, taking its network with it, meanwhile.
        let source_directory = self
            .open_name_parent(&root, &source_parent, false)
            .map_err(|error| missing_parent(error.into(), parent))?;
        let source_lock = NameLock::of(source_directory, &source_parent, source_repo)
            .map_err(|error| missing_parent(error, parent))?;
        let source = self
            .live_location(&root, source_lock.parent(), &source_parent, source_repo)?
            .ok_or_else(|| RepositoriesDirectoryError::Missing(parent.to_owned()))?;
        let lock = NameLock::of(
            self.open_name_parent(&root, &target_parent, true)?,
            &target_parent,
            target_repo,
        )?;
        sweep(lock.parent(), target_repo)?;
        sweep_name_records(lock.parent(), target_repo)?;
        if self
            .live_location(&root, lock.parent(), &target_parent, target_repo)?
            .is_some()
        {
            return Err(RepositoriesDirectoryError::Exists(name.to_owned()));
        }
        let network = self.network(source.network);
        let head =
            RepositoryHead::initial(network.publications(source.repository).read()?.envelope);
        let location = RepositoryLocationRecord {
            network: source.network,
            repository: Uuid::new_v4(),
        };
        let heads = root
            .child(OsStr::new(NETWORKS))?
            .child(OsStr::new(&source.network.simple().to_string()))?
            .child(OsStr::new(HEADS))?;
        let id = location.repository.simple().to_string();
        heads.mkdir(OsStr::new(&id))?;
        let repository = heads.child(OsStr::new(&id))?;
        crate::publication::initialize_unpublished(&repository, OsStr::new(HEAD_FILE), head)?;
        heads.sync()?;
        write_location(lock.parent(), &target_parent, target_repo, location)?;
        Ok(PlacedRepository { location, head })
    }

    /// Deletes the repository `name`: its head, and its network with it when no
    /// other repository is left in it. Removing the network refuses while its store
    /// is open, here or in another process; removing only a head does not need the
    /// store closed, since the head is not in it.
    pub fn delete(&self, name: &str) -> Result<(), RepositoriesDirectoryError> {
        fn deleting(step: &str, error: io::Error) -> io::Error {
            io::Error::new(error.kind(), format!("delete {step}: {error}"))
        }
        let (parent, repo) = self.name_path(name)?;
        let missing = || RepositoriesDirectoryError::Missing(name.to_owned());
        let on_missing = |error: io::Error| {
            if error.kind() == io::ErrorKind::NotFound {
                missing()
            } else {
                error.into()
            }
        };
        let root = self.store_directory(false).map_err(on_missing)?;
        let _gate = self.name_mutation_gate(&root, false)?;
        let opened = self
            .open_name_parent(&root, &parent, false)
            .map_err(on_missing)?;
        let lock = NameLock::of(opened, &parent, repo)?;
        let owner = lock.parent();
        sweep(owner, repo).map_err(|e| deleting("sweeping stages", e))?;
        sweep_name_records(owner, repo).map_err(|e| deleting("sweeping name records", e))?;
        let diagnostic = parent.join(repo);
        let location = read_location_at(owner, repo, &diagnostic)?.ok_or_else(missing)?;
        let network = self.network(location.network);
        let networks = root
            .child(OsStr::new(NETWORKS))
            .map_err(|e| deleting("opening networks", e))?;
        let network_name = location.network.simple().to_string();
        let repo_name = location.repository.simple().to_string();
        let network_name = OsStr::new(&network_name);
        let repo_name = OsStr::new(&repo_name);
        let mut removed_head = false;
        if let Some(network_dir) = optional_child(&networks, network_name)? {
            // Lock the network vnode itself, not a file inside it: a concurrent
            // last deletion can move/remove the directory while we wait, but
            // opening/recreating an inner lock would then race with cleanup.
            network_dir
                .lock()
                .map_err(|e| deleting("locking membership", e))?;
            if networks
                .matches(network_name, &network_dir)
                .or_else(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        Ok(false)
                    } else {
                        Err(error)
                    }
                })?
                && let Some(heads) = optional_child(&network_dir, OsStr::new(HEADS))?
                && let Some(head) = optional_child(&heads, repo_name)?
            {
                let mut others = false;
                heads
                    .names(|name, is_directory, _| {
                        if is_directory
                            && name != repo_name
                            && name
                                .to_str()
                                .is_some_and(|name| Uuid::try_parse(name).is_ok())
                        {
                            others = true;
                        }
                        Ok(())
                    })
                    .map_err(|e| deleting("listing sibling heads", e))?;
                let (source, from, doomed, store_lock) = if others {
                    (&heads, repo_name, &head, None)
                } else {
                    let store_lock = lock_closed_store(
                        &network_dir
                            .child(OsStr::new("storage"))
                            .map_err(|e| deleting("opening storage", e))?,
                        network.root(),
                    )
                    .map_err(|e| match e {
                        RepositoryDirectoryError::Io(e) => {
                            RepositoryDirectoryError::Io(deleting("locking storage", e))
                        }
                        other => other,
                    })?;
                    (&networks, network_name, &network_dir, Some(store_lock))
                };
                let marker =
                    write_marker(doomed).map_err(|e| deleting("writing tombstone marker", e))?;
                let tombstone = hidden_unique(repo, TOMBSTONE_INFIX);
                install_child(source, from, doomed, owner, &tombstone)
                    .map_err(|e| deleting("installing tombstone", e))?;
                sync_rename(source, Some(owner), &marker)
                    .map_err(|e| deleting("syncing tombstone rename", e))?;
                drop(store_lock);
                owner
                    .unlink(repo)
                    .map_err(|e| deleting("unlinking name", e))?;
                owner
                    .sync()
                    .map_err(|e| deleting("syncing name removal", e))?;
                owner
                    .remove_marked_child(&tombstone, doomed, OsStr::new(MARKER_NAME), &marker)
                    .map_err(|e| deleting("removing tombstone", e))?;
                removed_head = true;
            }
        }
        if !removed_head {
            // A crash left the name behind its head.
            owner
                .unlink(repo)
                .map_err(|e| deleting("unlinking name", e))?;
        }
        owner.sync().map_err(|e| deleting("syncing owner", e))?;
        Ok(())
    }

    /// A stable lock file: never unlink it. Closing the handle (including on
    /// process exit) releases the gate. Ordinary name mutations take it shared;
    /// import publication takes it exclusively instead of retaining a set of
    /// per-name locks.
    pub(crate) fn name_mutation_gate(
        &self,
        root: &Directory,
        exclusive: bool,
    ) -> Result<File, RepositoriesDirectoryError> {
        let file = root.lock_file(OsStr::new(NAME_MUTATION_LOCK))?;
        let lock = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match lock {
            Ok(()) => Ok(file),
            Err(fs::TryLockError::WouldBlock) if exclusive => {
                Err(RepositoriesDirectoryError::NameMutationsInProgress)
            }
            Err(fs::TryLockError::WouldBlock) => Err(RepositoriesDirectoryError::ImportInProgress),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// `names/<owner>` and `<repo>` for `owner/repo`.
    pub(crate) fn name_path<'a>(
        &self,
        name: &'a str,
    ) -> Result<(PathBuf, &'a OsStr), RepositoriesDirectoryError> {
        let mut segments = name.split('/');
        match (segments.next(), segments.next(), segments.next()) {
            (Some(owner), Some(repo), None) if is_name_segment(owner) && is_name_segment(repo) => {
                Ok((self.root.join(NAMES).join(owner), OsStr::new(repo)))
            }
            _ => Err(RepositoriesDirectoryError::InvalidName(name.to_owned())),
        }
    }

    /// The configured store root is the anchor for names, networks and imports.
    pub(crate) fn store_directory(&self, provision: bool) -> io::Result<Directory> {
        if provision {
            Directory::provision(&self.root)
        } else {
            Directory::open(&self.root)
        }
    }

    pub(crate) fn open_name_parent(
        &self,
        root: &Directory,
        path: &Path,
        provision: bool,
    ) -> io::Result<Directory> {
        // `path` was built by name_path from a validated owner and fixed namespace.
        let owner = path.file_name().expect("name path has an owner");
        let names = OsStr::new(NAMES);
        if provision {
            root.provision_child(names)?.provision_child(owner)
        } else {
            root.child(names)?.child(owner)
        }
    }

    /// The location `<repo>` in `parent` names, when its head is there.
    pub(crate) fn live_location(
        &self,
        root: &Directory,
        parent: &Directory,
        path: &Path,
        repo: &OsStr,
    ) -> Result<Option<RepositoryLocationRecord>, RepositoriesDirectoryError> {
        if let Some(location) = read_location_at(parent, repo, &path.join(repo))?
            && let Some(networks) = optional_child(root, OsStr::new(NETWORKS))?
            && let Some(network) = optional_child(
                &networks,
                OsStr::new(&location.network.simple().to_string()),
            )?
            && network_has_head(&network, location.repository)?
        {
            return Ok(Some(location));
        }
        Ok(None)
    }
}

/// A fork network's directory: its packed store in `storage/`, and each
/// repository's head in `heads/<repository>/repository.head`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkDirectory {
    root: PathBuf,
}

impl NetworkDirectory {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The packed store's directory.
    #[must_use]
    pub fn storage(&self) -> PathBuf {
        self.root.join("storage")
    }

    /// The directory of `repository`'s head.
    #[must_use]
    pub fn head_directory(&self, repository: Uuid) -> PathBuf {
        self.root
            .join(HEADS)
            .join(repository.as_simple().to_string())
    }

    /// `repository`'s head file.
    #[must_use]
    pub fn head(&self, repository: Uuid) -> PathBuf {
        self.head_directory(repository).join(HEAD_FILE)
    }

    /// `repository`'s head.
    #[must_use]
    pub fn publications(&self, repository: Uuid) -> LocalPublicationStore {
        LocalPublicationStore::new(self.head(repository))
    }

    /// The repositories with a head here.
    pub fn repositories(&self) -> io::Result<Vec<Uuid>> {
        let entries = match fs::read_dir(self.root.join(HEADS)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut repositories = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if let Some(repository) = entry
                .file_name()
                .to_str()
                .and_then(|name| Uuid::try_parse(name).ok())
            {
                repositories.push(repository);
            }
        }
        repositories.sort_unstable();
        Ok(repositories)
    }

    /// Opens the packed store. It stays locked against other opens and against
    /// [`RepositoriesDirectory::delete`] until closed or dropped.
    pub fn open_store(&self) -> Result<PackedObjectStore, ObjectStoreError> {
        PackedObjectStore::open(self.storage())
    }

    /// The files that make up the network, for copying it: its store's state, as
    /// [`RepositoryDirectory::files`] lists it, and every repository's head. The list
    /// and the files agree only while nothing writes to the network; a server holds
    /// it quiesced meanwhile (`wheat_server::registry::Registry::quiesce` on any of
    /// its repositories).
    pub fn files(&self) -> io::Result<Vec<RepositoryFile>> {
        let mut files = Vec::new();
        list_store_files(&self.storage(), Path::new("storage"), &mut files)?;
        for repository in self.repositories()? {
            let directory = Path::new(HEADS).join(repository.as_simple().to_string());
            for entry in fs::read_dir(self.root.join(&directory))? {
                let entry = entry?;
                let name = entry.file_name();
                if entry.file_type()?.is_file() && !is_repository_leftover(&name) {
                    files.push(RepositoryFile::new(&entry, directory.join(name), false)?);
                }
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// Copies the network to `destination` (see [`Self::files`] for when that is
    /// consistent), which must not exist yet, like [`RepositoryDirectory::copy_to`].
    /// Returns the files copied.
    pub fn copy_to(
        &self,
        destination: &NetworkDirectory,
    ) -> Result<Vec<RepositoryFile>, RepositoryDirectoryError> {
        let files = self.files()?;
        copy_files(
            &self.root,
            &files,
            &RepositoryDirectory::new(&destination.root),
        )?;
        Ok(files)
    }
}

fn is_name_segment(segment: &str) -> bool {
    !segment.is_empty() && !segment.starts_with('.') && !segment.contains(['\\', '\0'])
}

fn optional_open(opened: io::Result<Directory>) -> io::Result<Option<Directory>> {
    match opened {
        Ok(opened) => Ok(Some(opened)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn optional_child(parent: &Directory, name: &OsStr) -> io::Result<Option<Directory>> {
    optional_open(parent.child(name))
}

pub(crate) fn network_has_head(network: &Directory, repository: Uuid) -> io::Result<bool> {
    if let Some(heads) = optional_child(network, OsStr::new(HEADS))?
        && let Some(head) = optional_child(&heads, OsStr::new(&repository.simple().to_string()))?
    {
        return head.has_file(OsStr::new(HEAD_FILE));
    }
    Ok(false)
}

pub(crate) fn read_location_at(
    parent: &Directory,
    name: &OsStr,
    path: &Path,
) -> Result<Option<RepositoryLocationRecord>, RepositoriesDirectoryError> {
    let mut file = match parent.read_file(name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    decode_repository_location(&bytes)
        .map(Some)
        .map_err(|error| RepositoriesDirectoryError::Location(path.to_owned(), error))
}

/// Writes the name record `<repo>` in `parent`, replacing one whose head is gone.
/// The caller holds the name's lock or the exclusive name-mutation gate.
pub(crate) fn write_location(
    parent: &Directory,
    path: &Path,
    repo: &OsStr,
    location: RepositoryLocationRecord,
) -> Result<(), RepositoriesDirectoryError> {
    let record = path.join(repo);
    let bytes = encode_repository_location(location)
        .map_err(|error| RepositoriesDirectoryError::Location(record.clone(), error))?;
    let temporary = hidden_unique(repo, NAME_INFIX);
    let written = (|| {
        let mut file = parent.create_file(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        parent.replace(&temporary, repo)?;
        parent.sync()?;
        // Directory fsync does not request a device-cache flush on macOS.
        #[cfg(target_os = "macos")]
        file.sync_all()?;
        Ok::<_, io::Error>(())
    })();
    if written.is_err() {
        let _ = parent.unlink(&temporary);
    }
    Ok(written?)
}

/// Removes the name records of `<repo>` a crash left half written in `parent`. The
/// caller holds the name's lock.
pub(crate) fn sweep_name_records(parent: &Directory, repo: &OsStr) -> io::Result<()> {
    let mut prefix = OsStr::new(".").to_os_string();
    prefix.push(repo);
    prefix.push(NAME_INFIX);
    let prefix = prefix.as_encoded_bytes();
    parent.names(|name, _, is_file| {
        let bytes = name.as_encoded_bytes();
        if is_file && bytes.starts_with(prefix) && bytes.ends_with(HIDDEN_SUFFIX.as_bytes()) {
            parent.unlink(name)?;
        }
        Ok(())
    })
}

/// A fork's parent that is locked is reported as such; one with no directory for
/// its owner yet does not exist.
fn missing_parent(error: RepositoryDirectoryError, parent: &str) -> RepositoriesDirectoryError {
    match error {
        RepositoryDirectoryError::Io(io) if io.kind() == io::ErrorKind::NotFound => {
            RepositoriesDirectoryError::Missing(parent.to_owned())
        }
        error => error.into(),
    }
}
