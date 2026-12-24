//! A repository on disk, as a server serves it: a packed store in `storage/` and
//! the publication head in `repository.head`.
//!
//! A repository is created whole or not at all. It is built in a hidden sibling
//! (`.{name}.wheat-stage-{id}.tmp`) and renamed into place once complete, and it is
//! deleted by renaming it to a hidden tombstone (`.{name}.wheat-deleted-{id}.tmp`)
//! first, so it vanishes at once. Both hold `.{name}.wheat.lock` meanwhile, and both
//! sweep the stages and tombstones a crash left under that name. A swept directory
//! must hold the marker file this module writes, so nothing else is ever removed.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use thiserror::Error;
use uuid::Uuid;
use wheat_core::{CanonicalObjectError, Repository, Tree, ViewLabelManifestRecord};

use crate::directory_fs::Directory;
use crate::packed::{files::StoreFile, settlement::ProvisionalStage};
use crate::repositories_directory::HEAD_FILE;
use crate::{
    LocalPublicationStore, ObjectStoreError, PackedObjectStore, RepositoryHead,
    RepositoryPublicationError, RepositoryPublisher,
};

mod owned_copy;

pub(crate) use owned_copy::{CopiedStorageHandles, OwnedCopyStorage};

pub(crate) const MARKER_NAME: &str = "stage.marker";
const MARKER: &[u8] = b"wheat-repository-stage-v1\n";
const STAGE_INFIX: &str = ".wheat-stage-";
pub(crate) const TOMBSTONE_INFIX: &str = ".wheat-deleted-";
const SWEPT_INFIX: &str = ".wheat-";
pub(crate) const HIDDEN_SUFFIX: &str = ".tmp";

#[derive(Debug, Error)]
pub enum RepositoryDirectoryError {
    #[error("repository directory has no parent directory")]
    MissingParent,
    #[error("repository directory already exists: {0}")]
    Exists(PathBuf),
    #[error("repository directory does not exist: {0}")]
    Missing(PathBuf),
    #[error("not a repository directory: {0}")]
    NotARepository(PathBuf),
    #[error("another create or delete holds repository directory {0}")]
    Locked(PathBuf),
    #[error("repository is open: {0}")]
    InUse(PathBuf),
    #[error("invalid first label")]
    Label(#[source] CanonicalObjectError),
    #[error("repository directory I/O failed")]
    Io(#[from] io::Error),
    #[error("repository storage failed")]
    Store(#[from] ObjectStoreError),
    #[error("publishing the first envelope failed")]
    Publication(#[from] RepositoryPublicationError),
}

/// A repository directory: `storage/` and `repository.head` under one root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoryDirectory {
    root: PathBuf,
}

impl RepositoryDirectory {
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

    /// The publication head's file.
    #[must_use]
    pub fn head(&self) -> PathBuf {
        self.root.join(HEAD_FILE)
    }

    /// The publication head.
    #[must_use]
    pub fn publications(&self) -> LocalPublicationStore {
        LocalPublicationStore::new(self.head())
    }

    /// Whether a repository is here: its head and its packed store's.
    #[must_use]
    pub fn is_repository(&self) -> bool {
        self.head().is_file() && self.storage().join("packed").join("catalog.head").is_file()
    }

    /// The files that make up the repository, for copying it: its head and its
    /// store's payload, without locks, temporary files, or the local locator.
    /// The copy creates its own locator. The list and the files agree only while
    /// nothing writes to the repository; a server holds it quiesced meanwhile
    /// (`wheat_server::registry::Registry::quiesce`). Reading may go on. A store
    /// open with deferred durability (`PackedObjectStore::open_deferred`, never a
    /// server's) keeps what it writes ahead in a segment it publishes only when
    /// closed; a copy of it holds what a crash would leave.
    pub fn files(&self) -> io::Result<Vec<RepositoryFile>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let name = entry.file_name();
            if file_type.is_dir() && name == "storage" {
                list_store_files(&entry.path(), Path::new(&name), &mut files)?;
            } else if file_type.is_file() && !is_repository_leftover(&name) {
                files.push(RepositoryFile::new(&entry, PathBuf::from(name), false)?);
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// Copies the repository to `destination` (see [`Self::files`] for when that is
    /// consistent), which must not exist yet. The copy is made in a hidden stage
    /// and renamed into place once complete and durable, like [`Self::create_empty`].
    /// Returns the files copied.
    pub fn copy_to(
        &self,
        destination: &RepositoryDirectory,
    ) -> Result<Vec<RepositoryFile>, RepositoryDirectoryError> {
        let files = self.files()?;
        copy_files(&self.root, &files, destination)?;
        Ok(files)
    }

    /// Opens the packed store. It stays locked against other opens and against
    /// [`Self::delete`] until closed or dropped.
    pub fn open_store(&self) -> Result<PackedObjectStore, ObjectStoreError> {
        PackedObjectStore::open(self.storage())
    }

    /// Creates the repository with a first envelope over an empty tree, in which
    /// `label` names the base view. Fails if the directory exists.
    pub async fn create_empty(
        &self,
        label: &str,
    ) -> Result<RepositoryHead, RepositoryDirectoryError> {
        let mut pending = self.begin_create()?;
        let stage = pending.verified_directory()?;
        let head = initialize_empty(&stage.storage(), &stage.publications(), label).await?;
        pending.sync_stage()?;
        pending.install()?;
        pending.sync_parent()?;
        Ok(head)
    }

    /// Starts creating this repository: takes its name's lock, refuses an existing
    /// directory, sweeps what crashes left, and makes an empty hidden stage to build
    /// it in. [`PendingRepository::install`] puts it in place; dropping the
    /// [`PendingRepository`] first removes the stage.
    pub fn begin_create(&self) -> Result<PendingRepository, RepositoryDirectoryError> {
        let (parent, name) = self.parent_and_name()?;
        let directory = Directory::open(parent)?;
        let lock = NameLock::of(directory, parent, name)?;
        if lock.parent().contains(name)? {
            return Err(RepositoryDirectoryError::Exists(self.root.clone()));
        }
        PendingRepository::stage(lock, name, self.root.clone(), None)
    }

    /// Deletes the repository. Refuses while its store is open, here or in another
    /// process, and anything that is not a repository directory.
    pub fn delete(&self) -> Result<(), RepositoryDirectoryError> {
        let (parent, name) = self.parent_and_name()?;
        let lock = NameLock::of(Directory::open(parent)?, parent, name)?;
        let parent = lock.parent();
        sweep(parent, name)?;
        if !parent.contains(name)? {
            return Err(RepositoryDirectoryError::Missing(self.root.clone()));
        }
        let repository = parent.child(name)?;
        let storage =
            crate::repositories_directory::optional_child(&repository, OsStr::new("storage"))?;
        let packed = storage
            .as_ref()
            .map(|storage| {
                crate::repositories_directory::optional_child(storage, OsStr::new("packed"))
            })
            .transpose()?
            .flatten();
        if !repository.has_file(OsStr::new("repository.head"))?
            || !packed
                .as_ref()
                .map(|packed| packed.has_file(OsStr::new("catalog.head")))
                .transpose()?
                .unwrap_or(false)
        {
            return Err(RepositoryDirectoryError::NotARepository(self.root.clone()));
        }
        let store_lock = lock_closed_store(
            storage.as_ref().expect("packed directory requires storage"),
            &self.root,
        )?;
        let marker = write_marker(&repository)?;
        let tombstone = hidden_unique(name, TOMBSTONE_INFIX);
        install_child(parent, name, &repository, parent, &tombstone)?;
        sync_rename(parent, None, &marker)?;
        drop(store_lock);
        parent.remove_marked_child(&tombstone, &repository, OsStr::new(MARKER_NAME), &marker)?;
        parent.sync()?;
        Ok(())
    }

    fn parent_and_name(&self) -> Result<(&Path, &OsStr), RepositoryDirectoryError> {
        let parent = self
            .root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or(RepositoryDirectoryError::MissingParent)?;
        let name = self
            .root
            .file_name()
            .ok_or(RepositoryDirectoryError::MissingParent)?;
        Ok((parent, name))
    }
}

/// Publishes, through `publications`, a first envelope over an empty tree in a new
/// packed store in `storage`, in which `label` names the base view.
pub(crate) async fn initialize_empty(
    storage: &Path,
    publications: &LocalPublicationStore,
    label: &str,
) -> Result<RepositoryHead, RepositoryDirectoryError> {
    let repository = Repository::new(Tree::new());
    let labels = ViewLabelManifestRecord::new([(label, repository.base_view().id)])
        .map_err(RepositoryDirectoryError::Label)?;
    let objects = PackedObjectStore::create(storage)?;
    let content = objects.content_store();
    let publisher = RepositoryPublisher::new(&objects, &content, publications);
    let closure = publisher.prepare(&repository).await?;
    let envelope = publisher.stage_envelope(closure.state.id, &labels).await?;
    let head = publisher.initialize_envelope(envelope).await?;
    drop(content);
    objects.close()?;
    Ok(head)
}

/// Copies `files`, listed under `source`, to `destination`, which must not exist yet:
/// into a hidden stage, renamed into place once complete and durable.
pub(crate) fn copy_files(
    source: &Path,
    files: &[RepositoryFile],
    destination: &RepositoryDirectory,
) -> Result<(), RepositoryDirectoryError> {
    use crate::network_bundle::{COPY_BUFFER_BYTES, PayloadParents, copy_opened_hashed};
    let mut pending = destination.begin_create()?;
    {
        let stage = OwnedCopyStorage::create(&pending)?;
        let source_held = Directory::open(source)?;
        let mut targets = PayloadParents::new(stage.root(), 0).with_storage(stage.storage());
        let mut sources = PayloadParents::new(&source_held, 0).with_prefix_limit(4);
        let mut buffer = vec![0; COPY_BUFFER_BYTES];
        let mut inventory = Vec::new();
        for file in files {
            let (parent, leaf) = targets.enter(&file.path, true)?;
            let (source_parent, source_leaf) = sources.enter(&file.path, false)?;
            let input = source_parent.read_file(source_leaf)?;
            let digest = copy_opened_hashed(input, &file.path, file.len, parent, leaf, &mut buffer)
                .map_err(io::Error::other)?;
            if let Ok(relative) = file.path.strip_prefix("storage") {
                inventory.push((relative, file.len, digest));
            }
        }
        drop((targets, sources));
        drop(source_held);
        PackedObjectStore::reconstruct_staged_locator(&stage, inventory)?;
        stage.verify()?;
        pending.sync_stage()?;
        stage.verify()?;
    }
    pending.install()?;
    pending.sync_parent()?;
    Ok(())
}

/// Takes the lock the packed store in `storage` holds while open, refusing with
/// [`RepositoryDirectoryError::InUse`] (naming `owner`) while it is.
pub(crate) fn lock_closed_store(
    storage: &Directory,
    owner: &Path,
) -> Result<File, RepositoryDirectoryError> {
    let lock = storage
        .child(OsStr::new("packed"))?
        .lock_file(OsStr::new("catalog.lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(fs::TryLockError::WouldBlock) => {
            Err(RepositoryDirectoryError::InUse(owner.to_path_buf()))
        }
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// One file of a repository, as [`RepositoryDirectory::files`] lists it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepositoryFile {
    /// Its path under the repository's root.
    pub path: PathBuf,
    /// Its length when listed. A copy takes this much of it.
    pub len: u64,
    /// Whether it never changes once written, so a copy made earlier that has it has
    /// all of it: an incremental backup uploads it once.
    pub immutable: bool,
}

impl RepositoryFile {
    pub(crate) fn new(entry: &fs::DirEntry, path: PathBuf, immutable: bool) -> io::Result<Self> {
        Ok(Self {
            path,
            len: entry.metadata()?.len(),
            immutable,
        })
    }
}

/// Whether `name`, in a repository's root, is something other than its state: the
/// head's lock, a stage's marker, or a head being written.
pub(crate) fn is_repository_leftover(name: &OsStr) -> bool {
    name == "repository.lock"
        || name == MARKER_NAME
        || name.as_encoded_bytes().ends_with(HIDDEN_SUFFIX.as_bytes())
}

/// Adds the files of the packed store under `directory`, whose path under the
/// repository is `relative`, to `files`.
pub(crate) fn list_store_files(
    directory: &Path,
    relative: &Path,
    files: &mut Vec<RepositoryFile>,
) -> io::Result<()> {
    // The store subtree starts one directory below the repository root. Reserve
    // another level for `structure/` when this listing is exported as a bundle.
    crate::durability::walk_stage(directory, 2, |in_store, entry| {
        if matches!(entry, crate::directory_fs::WalkEntry::File { .. }) {
            let classification = crate::packed::files::classify(in_store);
            if classification != StoreFile::Skipped {
                files.push(RepositoryFile {
                    path: relative.join(in_store),
                    len: entry.file_len()?.expect("regular file entry"),
                    immutable: classification == StoreFile::Immutable,
                });
            }
        }
        Ok(())
    })
}

/// A repository being built in a hidden stage; see
/// [`RepositoryDirectory::begin_create`].
#[derive(Debug)]
pub struct PendingRepository {
    lock: NameLock,
    stage: RepositoryDirectory,
    stage_name: OsString,
    stage_handle: Directory,
    marker: File,
    destination: PathBuf,
    destination_parent: Option<Directory>,
    installed: bool,
}

impl PendingRepository {
    /// `destination_parent` is absent for a sibling install. For a cross-directory
    /// install, the caller opens it from the same store anchor as the source lock.
    pub(crate) fn stage(
        lock: NameLock,
        name: &OsStr,
        destination: PathBuf,
        destination_parent: Option<Directory>,
    ) -> Result<Self, RepositoryDirectoryError> {
        let parent = lock.parent();
        sweep(parent, name)?;
        let stage_name = hidden_unique(name, STAGE_INFIX);
        parent.mkdir(&stage_name)?;
        let stage_handle = parent.child(&stage_name)?;
        let marker = match write_marker(&stage_handle) {
            Ok(marker) => marker,
            Err(error) => {
                let _ = parent.remove_child(&stage_name, &stage_handle);
                return Err(error.into());
            }
        };
        let stage = RepositoryDirectory::new(lock.path.join(&stage_name));
        Ok(Self {
            lock,
            stage,
            stage_name,
            stage_handle,
            marker,
            destination,
            destination_parent,
            installed: false,
        })
    }

    pub(crate) fn parent(&self) -> &Directory {
        self.lock.parent()
    }

    /// The stage's nominal location, for diagnostics and inspection only.
    /// Use [`Self::verified_directory`] before a path-based payload operation.
    #[must_use]
    pub fn directory(&self) -> &RepositoryDirectory {
        &self.stage
    }

    /// Authenticate the stage pathname before a path-only backend uses it.
    /// The private namespace must remain stable throughout that backend's work.
    pub fn verified_directory(&self) -> Result<&RepositoryDirectory, RepositoryDirectoryError> {
        let parent = Directory::open(&self.lock.path)?;
        if !parent.matches(&self.stage_name, &self.stage_handle)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "private stage pathname no longer names the opened directory",
            )
            .into());
        }
        Ok(&self.stage)
    }

    pub(crate) fn stage_handle(&self) -> &Directory {
        &self.stage_handle
    }

    /// Write a first head only inside this private directory. This records a
    /// candidate for the eventual directory install; it is not a durable
    /// publication. Close the payload writers and sync the stage before install.
    pub fn initialize_private_head(
        &self,
        head: RepositoryHead,
    ) -> Result<(), RepositoryDirectoryError> {
        crate::publication::initialize_private(&self.stage_handle, OsStr::new(HEAD_FILE), head)
            .map_err(RepositoryPublicationError::from)?;
        Ok(())
    }

    /// Makes the contents durable through the held stage handle, after which a packed
    /// store a deferred writer left there is no longer provisional. Call after closing
    /// writers: it fails while that store is open.
    pub fn sync_stage(&self) -> io::Result<()> {
        let provisional = ProvisionalStage::hold(&self.stage_handle)?;
        crate::durability::sync_staged_handle(&self.stage_handle)?;
        provisional.map_or(Ok(()), ProvisionalStage::settled)
    }

    /// Renames the stage into place, never over an existing directory. The caller
    /// first closes the store and makes the stage durable ([`Self::sync_stage`]).
    pub fn install(&mut self) -> Result<(), RepositoryDirectoryError> {
        let parent = self.lock.parent();
        let destination = self.destination_parent.as_ref().unwrap_or(parent);
        let name = self
            .destination
            .file_name()
            .expect("destination has a name");
        match install_child(
            parent,
            &self.stage_name,
            &self.stage_handle,
            destination,
            name,
        ) {
            Ok(()) => {
                self.installed = true;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(RepositoryDirectoryError::Exists(self.destination.clone()))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Makes the installing rename durable, including both parents if it moved
    /// the stage across directories. Make the new entry durable first.
    pub fn sync_parent(&self) -> io::Result<()> {
        sync_rename(
            self.lock.parent(),
            self.destination_parent.as_ref(),
            &self.marker,
        )
    }
}

impl Drop for PendingRepository {
    fn drop(&mut self) {
        if !self.installed {
            let parent = self.lock.parent();
            if parent
                .remove_marked_child(
                    &self.stage_name,
                    &self.stage_handle,
                    OsStr::new(MARKER_NAME),
                    &self.marker,
                )
                .is_ok()
            {
                let _ = parent.sync();
            }
        }
    }
}

pub(crate) fn install_child(
    source: &Directory,
    from: &OsStr,
    child: &Directory,
    destination: &Directory,
    to: &OsStr,
) -> io::Result<()> {
    if !source.matches(from, child)? {
        return Err(io::ErrorKind::InvalidData.into());
    }
    source.install(from, destination, to)
}

pub(crate) fn sync_rename(
    source: &Directory,
    destination: Option<&Directory>,
    _marker: &File,
) -> io::Result<()> {
    if let Some(destination) = destination {
        destination.sync()?;
    }
    source.sync()?;
    // Directory fsync does not flush the device cache on macOS. The marker
    // handle moves with the stage and remains on the same volume.
    #[cfg(target_os = "macos")]
    _marker.sync_all()?;
    Ok(())
}

/// `.{name}{suffix}`.
fn hidden_name(name: &OsStr, suffix: &str) -> OsString {
    let mut hidden = OsString::from(".");
    hidden.push(name);
    hidden.push(suffix);
    hidden
}

/// `.{name}{infix}{a new id}.tmp`.
pub(crate) fn hidden_unique(name: &OsStr, infix: &str) -> OsString {
    let mut hidden = hidden_name(name, infix);
    hidden.push(Uuid::new_v4().to_string());
    hidden.push(HIDDEN_SUFFIX);
    hidden
}

/// A deleted repository can carry its original stage marker, so reuse it after
/// checking the contents instead of truncating an existing entry.
pub(crate) fn write_marker(directory: &Directory) -> io::Result<File> {
    let name = OsStr::new(MARKER_NAME);
    let mut marker = match directory.create_file(name) {
        Ok(mut marker) => {
            marker.write_all(MARKER)?;
            marker
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let mut marker = directory.read_file(name)?;
            if !has_exact_marker(&mut marker) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            marker
        }
        Err(error) => return Err(error),
    };
    // Verify the existing marker or finish a new one before a directory can move.
    marker.flush()?;
    marker.sync_all()?;
    directory.sync()?;
    Ok(marker)
}

/// Removes the stages and tombstones of `name` a crash left in `parent`.
pub(crate) fn sweep(parent: &Directory, name: &OsStr) -> io::Result<()> {
    let prefix = hidden_name(name, SWEPT_INFIX);
    let prefix = prefix.as_encoded_bytes();
    let mut removed = false;
    parent.names(|name, is_directory, _| {
        let candidate = name.as_encoded_bytes();
        if !is_directory
            || !candidate.starts_with(prefix)
            || !candidate.ends_with(HIDDEN_SUFFIX.as_bytes())
        {
            return Ok(());
        }
        let child = parent.child(name)?;
        if let Ok(mut marker) = child.read_file(OsStr::new(MARKER_NAME))
            && has_exact_marker(&mut marker)
        {
            parent.remove_marked_child(name, &child, OsStr::new(MARKER_NAME), &marker)?;
            removed = true;
        }
        Ok(())
    })?;
    if removed {
        parent.sync()?;
    }
    Ok(())
}

fn has_exact_marker(marker: &mut File) -> bool {
    let Ok(metadata) = marker.metadata() else {
        return false;
    };
    if metadata.len() != MARKER.len() as u64 {
        return false;
    }
    let mut contents = [0_u8; MARKER.len()];
    marker.read_exact(&mut contents).is_ok() && contents == MARKER
}

/// The lock one create or delete of a name holds, and its pinned directory.
#[derive(Debug)]
pub(crate) struct NameLock {
    /// Held open for as long as the lock is; only [`Self::identity`] reads it.
    #[cfg_attr(not(unix), expect(dead_code, reason = "held for its lock"))]
    file: File,
    parent: Directory,
    path: PathBuf,
}

impl NameLock {
    /// The lock of `name` in `parent`: `.{name}.wheat.lock`.
    pub(crate) fn of(
        parent: Directory,
        path: &Path,
        name: &OsStr,
    ) -> Result<Self, RepositoryDirectoryError> {
        let lock = hidden_name(name, ".wheat.lock");
        let file = parent.lock_file(&lock)?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file,
                parent,
                path: path.to_owned(),
            }),
            Err(fs::TryLockError::WouldBlock) => {
                Err(RepositoryDirectoryError::Locked(path.join(lock)))
            }
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub(crate) fn parent(&self) -> &Directory {
        &self.parent
    }

    #[cfg(unix)]
    pub(crate) fn identity(&self) -> io::Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let metadata = self.file.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }
}
