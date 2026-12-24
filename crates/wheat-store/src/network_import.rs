//! Placing a network from a bundle, or a standalone repository, in a repositories
//! directory.
//!
//! [`RepositoriesDirectory::import_network`] takes a bundle
//! ([`crate::StructureExport`] wrote it) and the names its repositories get here;
//! [`RepositoriesDirectory::adopt_repository`] takes a [`RepositoryDirectory`] (what
//! `wheat import` writes) and gives it a network of its own. Both add the content the
//! heads reach to the directory's content store, copy the structure into a stage,
//! validate every distinct state against the staged structure and that store, install
//! the stage as `networks/<network>` and write the names last.
//!
//! A bundle keeps its network and repository IDs; an adopted repository gets new ones.
//! The network's appearance in `networks/` is the commit point: it is renamed in whole,
//! never over another network, so an installed network is complete and valid. The
//! names follow it under the exclusive name-mutation gate, acquired after staging.
//! A per-network lock serializes imports of the same network and protects its
//! staging area. A crash after install can leave a network with some or all names
//! missing; running the same import again finds it,
//! checks no name outside the request points into it, and writes the names. Content
//! is only ever added, so what a failed import added is harmless.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
};

use thiserror::Error;
use uuid::Uuid;
use wheat_core::{
    BundleManifestRecord, CHUNKED_CONTENT_THRESHOLD, ContentId, RepositoryEnvelopeId,
    RepositoryLocationRecord, RepositoryStateId, VerifiedContent,
};

use crate::directory_fs::{Directory, PrivateFileMultipleLinks};

use crate::{
    BundleError, CollectionError, ContentSetStore, ContentStore, ContentStoreError,
    NetworkDirectory, ObjectStoreError, PackedObjectStore, PendingRepository, PlacedRepository,
    PublicationError, PublicationStore, RepositoriesDirectory, RepositoriesDirectoryError,
    RepositoryDirectory, RepositoryDirectoryError, RepositoryPublicationError, RepositoryReader,
    bundle_content_directory, bundle_structure_directory,
    network_bundle::{
        CONTENT, CONTENT_LIST, COPY_BUFFER_BYTES, MANIFEST, Merged, PayloadParents, STORAGE,
        STRUCTURE, copy_opened_hashed, put_batch, read_bundle_content_chunk_at,
        read_bundle_manifest_at, read_stage_head, verify_child,
    },
    packed::{bundle_source::BundleSource, files::is_reserved_copy_file},
    repositories_directory::{
        HEAD_FILE, HEADS, NAMES, NETWORKS, network_has_head, optional_child, read_location_at,
        write_location,
    },
    repository_directory::{NameLock, OwnedCopyStorage, sweep},
};

pub(crate) const IMPORTS: &str = ".wheat-imports";

/// How an import batches the content it adds, which bounds its memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImportLimits {
    /// Content read before it is written: at most this many bytes (one blob may go
    /// over) ...
    pub batch_bytes: usize,
    /// ... and this many blobs. Content IDs are also checked against the store this
    /// many at a time.
    pub batch_blobs: usize,
}

impl Default for ImportLimits {
    fn default() -> Self {
        Self {
            batch_bytes: 64 << 20,
            batch_blobs: 4096,
        }
    }
}

#[derive(Debug, Error)]
pub enum ImportError {
    #[error(transparent)]
    Bundle(#[from] BundleError),
    #[error(transparent)]
    Repositories(#[from] RepositoriesDirectoryError),
    #[error(transparent)]
    Directory(#[from] RepositoryDirectoryError),
    #[error("import I/O failed")]
    Io(#[from] io::Error),
    #[error("object storage failed")]
    Objects(#[from] ObjectStoreError),
    #[error("content storage failed")]
    Content(#[from] ContentStoreError),
    #[error("reading a head failed")]
    Head(#[from] PublicationError),
    #[error("reading a content set failed")]
    Collection(#[from] CollectionError),
    #[error("a head or state is invalid")]
    Repository(#[from] RepositoryPublicationError),
    #[error("the network contains no repositories to import")]
    EmptyNetwork,
    #[error("the bundle holds repository {0}, which has no name")]
    Unnamed(Uuid),
    #[error("a name is given for repository {0}, which the bundle does not hold")]
    UnknownRepository(Uuid),
    #[error("{0:?} names two repositories, or one repository has two names")]
    DuplicateName(String),
    #[error("the network is already here, and {0} names one of its repositories")]
    NamedElsewhere(String),
    #[error("a network import in progress already holds network {0}; retry the import")]
    NetworkImportInProgress(Uuid),
    #[error("network {0} was removed before publication; retry the import")]
    NetworkRemoved(Uuid),
    #[error("target name {0:?} aliases another target on this filesystem")]
    AliasedName(String),
    #[error("the manifest lists {0:?}, which is not a file of a network")]
    InvalidPath(String),
}

/// A network placed in a repositories directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportedNetwork {
    pub network: Uuid,
    /// Each repository with the name it was given and its head.
    pub repositories: Vec<(String, PlacedRepository)>,
    /// Whether the network was already there, from an import that stopped before it
    /// wrote the names, and this one only wrote them.
    pub resumed: bool,
}

/// One file to copy into the network.
struct IncomingFile {
    from: PathBuf,
    /// Its path under the network.
    to: PathBuf,
    length: u64,
    /// Expected wire digest, or the digest of the completed held copy after copying.
    digest: Option<[u8; 32]>,
}

struct Incoming {
    network: Uuid,
    repositories: Vec<Uuid>,
    files: Vec<IncomingFile>,
}

/// Where the content to add is read from.
enum Feed<'a> {
    /// The bundle's content list, and the packed store beside it.
    Bundle {
        bundle: &'a Path,
        directory: &'a Directory,
        manifest: &'a BundleManifestRecord,
    },
    /// What the repository's head reaches, in its own store.
    Directory(&'a RepositoryDirectory),
}

/// A name and where it goes.
struct Target<'a> {
    name: &'a str,
    parent: PathBuf,
    repo: &'a OsStr,
    location: RepositoryLocationRecord,
}

impl RepositoriesDirectory {
    /// Places the network the bundle at `bundle` holds, giving each repository the
    /// name `names` pairs with its ID; `content` is this directory's content store
    /// (see [`Self::open_content`]), which gets the bundle's content.
    ///
    /// Every repository needs a name. Importing a network that is here is refused,
    /// unless an earlier import of it stopped before writing the names, or already
    /// wrote the same ones. Reads and writes are blocking: call it from a thread that
    /// may block. The finalized bundle is opened read-only and must not change
    /// during import. No lock or derived index is written to the bundle.
    pub async fn import_network(
        &self,
        bundle: &Path,
        names: &[(Uuid, String)],
        content: &ContentStore,
    ) -> Result<ImportedNetwork, ImportError> {
        self.import_network_with(bundle, names, content, ImportLimits::default())
            .await
    }

    /// [`Self::import_network`] with `limits`.
    ///
    /// # Panics
    /// Panics if a limit is zero.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn import_network_with(
        &self,
        bundle: &Path,
        names: &[(Uuid, String)],
        content: &ContentStore,
        limits: ImportLimits,
    ) -> Result<ImportedNetwork, ImportError> {
        assert!(
            limits.batch_bytes != 0 && limits.batch_blobs != 0,
            "import limits must be nonzero"
        );
        let source = Directory::open(bundle)?;
        let manifest = read_bundle_manifest_at(&source)?;
        let incoming = incoming_bundle(bundle, &manifest)?;
        self.place(
            incoming,
            names,
            content,
            limits,
            Feed::Bundle {
                bundle,
                directory: &source,
                manifest: &manifest,
            },
        )
        .await
    }

    /// Places the repository in `source` as `name`, in a network of its own with new
    /// IDs; `content` is this directory's content store, which gets the content its
    /// head reaches. `source` must not change meanwhile. Its store is opened, which
    /// writes its lock.
    ///
    /// The copy of the store keeps the content records the original holds, which
    /// nothing reads here. Pool GC keeps them too, for now: dropping them is still to
    /// be built (`docs/design/wheat-network-maintenance.md`, Outstanding).
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn adopt_repository(
        &self,
        source: &RepositoryDirectory,
        name: &str,
        content: &ContentStore,
    ) -> Result<PlacedRepository, ImportError> {
        if !source.is_repository() {
            return Err(
                RepositoryDirectoryError::NotARepository(source.root().to_path_buf()).into(),
            );
        }
        let network = Uuid::new_v4();
        let repository = Uuid::new_v4();
        let mut files = Vec::new();
        for file in source.files()? {
            let to = if file.path == Path::new(HEAD_FILE) {
                Path::new(HEADS)
                    .join(repository.as_simple().to_string())
                    .join(HEAD_FILE)
            } else if file.path.starts_with(STORAGE) {
                file.path.clone()
            } else {
                continue;
            };
            files.push(IncomingFile {
                from: source.root().join(&file.path),
                to,
                length: file.len,
                digest: None,
            });
        }
        let incoming = Incoming {
            network,
            repositories: vec![repository],
            files,
        };
        let placed = self
            .place(
                incoming,
                &[(repository, name.to_owned())],
                content,
                ImportLimits::default(),
                Feed::Directory(source),
            )
            .await?;
        Ok(placed
            .repositories
            .into_iter()
            .next()
            .expect("one repository was placed")
            .1)
    }

    async fn place(
        &self,
        mut incoming: Incoming,
        names: &[(Uuid, String)],
        content: &ContentStore,
        limits: ImportLimits,
        feed: Feed<'_>,
    ) -> Result<ImportedNetwork, ImportError> {
        let targets = self.targets(&incoming, names)?;
        // Empty owner directories are not names. Provision them outside the
        // publication window; no ordinary mutation removes these directories.
        let root = self.store_directory(true)?;
        let mut previous_parent = None;
        for target in &targets {
            if previous_parent != Some(&target.parent) {
                self.open_name_parent(&root, &target.parent, true)?;
                previous_parent = Some(&target.parent);
            }
        }
        let networks = root.provision_child(OsStr::new(NETWORKS))?;
        let id = incoming.network.simple().to_string();
        let imports = self.root().join(IMPORTS).join(&id);
        let stage_name = OsStr::new(&id);
        let import_dir = root
            .provision_child(OsStr::new(IMPORTS))?
            .provision_child(stage_name)?;
        let lock = NameLock::of(import_dir, &imports, stage_name).map_err(|error| match error {
            RepositoryDirectoryError::Locked(_) => {
                ImportError::NetworkImportInProgress(incoming.network)
            }
            error => error.into(),
        })?;
        let directory = self.network(incoming.network);
        let resumed_dir = optional_child(&networks, stage_name)?;
        let resumed = resumed_dir.is_some();
        let (staged, _resume_lock, networks) = if resumed {
            sweep(lock.parent(), stage_name)?;
            (None, Some(lock), Some(networks))
        } else {
            let staged = PendingRepository::stage(
                lock,
                stage_name,
                directory.root().to_path_buf(),
                Some(networks),
            )?;
            let stage = NetworkDirectory::new(staged.directory().root());
            let copied = OwnedCopyStorage::create(&staged)?;
            let stage_handle = copied.root();
            let storage = copied.storage();
            let (source, local_root) = match &feed {
                Feed::Bundle { directory, .. } => (directory.child(OsStr::new(STRUCTURE))?, None),
                Feed::Directory(directory) => {
                    (Directory::open(directory.root())?, Some(directory.root()))
                }
            };
            // A manifest is not required to list files in order. Group siblings
            // so both copy cursors open each directory only once per pass.
            incoming.files.sort_unstable_by(|a, b| a.to.cmp(&b.to));
            copy_incoming(
                &mut incoming.files,
                stage_handle,
                storage,
                &source,
                local_root,
            )?;
            drop(source);
            let heads = optional_child(stage_handle, OsStr::new(HEADS))?;
            let mut head_bytes = Vec::new();
            let mut envelopes = BTreeSet::new();
            for repository in &incoming.repositories {
                let missing = || BundleError::Mismatch(stage.head(*repository));
                let heads = heads.as_ref().ok_or_else(missing)?;
                let head =
                    read_stage_head(heads, *repository, &mut head_bytes).map_err(|error| {
                        match error {
                            PublicationError::Missing => ImportError::from(missing()),
                            error => error.into(),
                        }
                    })?;
                envelopes.insert(head.envelope);
            }
            add_content(content, &feed, limits).await?;
            PackedObjectStore::reconstruct_staged_locator(
                &copied,
                incoming.files.iter().filter_map(|file| {
                    file.to.strip_prefix(STORAGE).ok().map(|relative| {
                        (
                            relative,
                            file.length,
                            file.digest.expect("copy recorded its digest"),
                        )
                    })
                }),
            )?;
            copied.verify()?;
            validate_stage(copied.path(), envelopes, content).await?;
            copied.verify()?;
            if let Some(heads) = &heads {
                verify_child(stage_handle, HEADS, heads)?;
            }
            staged.sync_stage()?;
            let copied = copied.unbind();
            (Some((staged, copied, heads)), None, None)
        };

        // All ordinary mutations take a shared gate, so the exclusive guard
        // protects the complete set from check to publication with one handle.
        let _gate = self.name_mutation_gate(&root, true)?;
        self.check_targets(&root, &targets)?;
        if let Some((mut staged, copied, heads)) = staged {
            let copied = copied.bind(&staged)?;
            if let Some(heads) = &heads {
                verify_child(copied.root(), HEADS, heads)?;
            }
            drop(copied);
            staged.install()?;
            staged.sync_parent()?;
        } else {
            let networks = networks.as_ref().expect("resume retains its parents");
            let resumed = resumed_dir.as_ref().expect("resume retains its network");
            if !networks.matches(stage_name, resumed).unwrap_or(false) {
                return Err(ImportError::NetworkRemoved(incoming.network));
            }
            self.check_resume(&root, resumed, &directory, &incoming, &targets)?;
            // A prior attempt may have stopped between install and parent sync.
            networks.sync()?;
            #[cfg(target_os = "macos")]
            {
                let first = targets.first().expect("an import names a repository");
                resumed
                    .child(OsStr::new(HEADS))?
                    .child(OsStr::new(&first.location.repository.simple().to_string()))?
                    .read_file(OsStr::new(HEAD_FILE))?
                    .sync_all()?;
            }
        }

        let mut placed = Vec::with_capacity(targets.len());
        for target in targets {
            let parent = self.open_name_parent(&root, &target.parent, false)?;
            if self.live_location(&root, &parent, &target.parent, target.repo)?
                != Some(target.location)
            {
                write_location(&parent, &target.parent, target.repo, target.location)?;
            }
            placed.push((
                target.name.to_owned(),
                PlacedRepository {
                    location: target.location,
                    head: directory.publications(target.location.repository).read()?,
                },
            ));
        }
        Ok(ImportedNetwork {
            network: incoming.network,
            repositories: placed,
            resumed,
        })
    }

    /// Check all names before committing a network or writing a name. Import
    /// stages are swept under their network lock, not beside each name. Ordinary
    /// mutations still sweep their own abandoned stages and name-record temps;
    /// such hidden entries cannot interfere with an import's publication.
    fn check_targets(&self, root: &Directory, targets: &[Target<'_>]) -> Result<(), ImportError> {
        #[cfg(unix)]
        let mut identities = std::collections::HashSet::with_capacity(targets.len());
        for target in targets {
            // Looking at the lock file's identity preserves the old lock-set
            // rejection of aliases, including filesystem-specific case folding.
            // Keep only one per-name handle open at a time.
            let lock = NameLock::of(
                self.open_name_parent(root, &target.parent, false)?,
                &target.parent,
                target.repo,
            )
            .map_err(|error| match error {
                RepositoryDirectoryError::Io(ref io)
                    if io
                        .get_ref()
                        .is_some_and(|cause| cause.is::<PrivateFileMultipleLinks>()) =>
                {
                    ImportError::AliasedName(target.name.to_owned())
                }
                error => error.into(),
            })?;
            #[cfg(unix)]
            if !identities.insert(lock.identity()?) {
                return Err(ImportError::AliasedName(target.name.to_owned()));
            }
            if let Some(existing) =
                self.live_location(root, lock.parent(), &target.parent, target.repo)?
                && existing != target.location
            {
                return Err(RepositoriesDirectoryError::Exists(target.name.to_owned()).into());
            }
        }
        Ok(())
    }

    /// Where each name goes, sorted by name. Every repository has exactly one name.
    fn targets<'a>(
        &self,
        incoming: &Incoming,
        names: &'a [(Uuid, String)],
    ) -> Result<Vec<Target<'a>>, ImportError> {
        if incoming.repositories.is_empty() {
            return Err(ImportError::EmptyNetwork);
        }
        let held = incoming
            .repositories
            .iter()
            .copied()
            .collect::<BTreeSet<_>>();
        let mut named = BTreeSet::new();
        let mut targets = Vec::with_capacity(names.len());
        for (repository, name) in names {
            if !held.contains(repository) {
                return Err(ImportError::UnknownRepository(*repository));
            }
            if !named.insert(*repository) {
                return Err(ImportError::DuplicateName(name.clone()));
            }
            let (parent, repo) = self.name_path(name)?;
            targets.push(Target {
                name,
                parent,
                repo,
                location: RepositoryLocationRecord {
                    network: incoming.network,
                    repository: *repository,
                },
            });
        }
        if let Some(unnamed) = held.difference(&named).next() {
            return Err(ImportError::Unnamed(*unnamed));
        }
        targets.sort_by(|a, b| a.name.cmp(b.name));
        if let Some(pair) = targets.windows(2).find(|pair| pair[0].name == pair[1].name) {
            return Err(ImportError::DuplicateName(pair[0].name.to_owned()));
        }
        Ok(targets)
    }

    /// Checks a network already here may take the names: it has every head, and no
    /// name outside `targets` points into it.
    fn check_resume(
        &self,
        root: &Directory,
        resumed: &Directory,
        directory: &NetworkDirectory,
        incoming: &Incoming,
        targets: &[Target<'_>],
    ) -> Result<(), ImportError> {
        #[cfg(target_os = "macos")]
        {
            // Installation follows checked locator close. A visible network
            // cannot get a new locator by resuming publication, and may already
            // have a live writer, so inspect the held leaf without opening SQLite.
            let storage = resumed.child(OsStr::new(STORAGE))?;
            crate::packed::files::require_copied_locator(&storage)?;
            verify_child(resumed, STORAGE, &storage)?;
        }
        for repository in &incoming.repositories {
            if !network_has_head(resumed, *repository)? {
                return Err(BundleError::Mismatch(directory.head(*repository)).into());
            }
        }
        let ours = targets
            .iter()
            .map(|target| (target.name.to_owned(), target.location))
            .collect::<BTreeMap<_, _>>();
        for (name, location) in self.names_in_network_at(root, resumed, incoming.network)? {
            if ours.get(&name) != Some(&location) {
                return Err(ImportError::NamedElsewhere(name));
            }
        }
        Ok(())
    }

    /// The names whose repository is in `network`, with where they point. Reads
    /// every name, so it costs the number of repositories the directory holds.
    pub fn names_in_network(
        &self,
        network: Uuid,
    ) -> Result<Vec<(String, RepositoryLocationRecord)>, ImportError> {
        let root = self.store_directory(false)?;
        let networks = root.child(OsStr::new(NETWORKS))?;
        let Some(opened) = optional_child(&networks, OsStr::new(&network.simple().to_string()))?
        else {
            return Ok(Vec::new());
        };
        self.names_in_network_at(&root, &opened, network)
    }

    fn names_in_network_at(
        &self,
        root: &Directory,
        opened: &Directory,
        network: Uuid,
    ) -> Result<Vec<(String, RepositoryLocationRecord)>, ImportError> {
        let names = root.child(OsStr::new(NAMES))?;
        let mut found = Vec::new();
        // Capture decode errors outside the I/O callback's error type.
        let mut record_error = None;
        names
            .names(|owner_name, is_dir, _| {
                if !is_dir || owner_name.as_encoded_bytes().starts_with(b".") {
                    return Ok(());
                }
                let owner = names.child(owner_name)?;
                owner.names(|repo, _, is_file| {
                    if !is_file || repo.as_encoded_bytes().starts_with(b".") {
                        return Ok(());
                    }
                    let path = self.root().join(NAMES).join(owner_name).join(repo);
                    let location = match read_location_at(&owner, repo, &path) {
                        Ok(location) => location,
                        Err(error) => {
                            record_error = Some(error);
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                    };
                    if let Some(location) = location
                        && location.network == network
                        && network_has_head(opened, location.repository)?
                    {
                        let owner = owner_name.to_string_lossy();
                        let repo = repo.to_string_lossy();
                        found.push((format!("{owner}/{repo}"), location));
                    }
                    Ok(())
                })
            })
            .map_err(|error| record_error.map_or_else(|| error.into(), ImportError::from))?;
        Ok(found)
    }
}

/// What the bundle's manifest says to copy, with each path checked: a manifest is
/// input from outside.
fn incoming_bundle(
    bundle: &Path,
    manifest: &BundleManifestRecord,
) -> Result<Incoming, ImportError> {
    let structure = bundle_structure_directory(bundle);
    let heads = manifest
        .repositories
        .iter()
        .map(|repository| {
            (
                Path::new(HEADS)
                    .join(repository.as_simple().to_string())
                    .join(HEAD_FILE),
                *repository,
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut files = Vec::with_capacity(manifest.files.len());
    for file in &manifest.files {
        let to = network_path(&file.path, &heads)
            .ok_or_else(|| ImportError::InvalidPath(file.path.clone()))?;
        files.push(IncomingFile {
            from: structure.join(&to),
            to,
            length: file.length,
            digest: Some(file.digest),
        });
    }
    Ok(Incoming {
        network: manifest.network,
        repositories: manifest.repositories.clone(),
        files,
    })
}

/// `path` as a path under the network, when it is a store file or one of `heads`.
fn network_path(path: &str, heads: &BTreeMap<PathBuf, Uuid>) -> Option<PathBuf> {
    if path.is_empty() || path.contains(['\\', '\0']) {
        return None;
    }
    let mut parts = path.split('/');
    let first = parts.next()?;
    let mut count = 1;
    for part in parts {
        count += 1;
        // A bundle's stage has an extra `structure/` directory. Including it,
        // directory depth equals the number of components in this file path.
        if matches!(part, "" | "." | "..") || crate::durability::check_stage_depth(count).is_err() {
            return None;
        }
    }
    let relative = PathBuf::from(path);
    let in_store = count > 1 && first == STORAGE;
    if in_store {
        let storage_relative = relative.strip_prefix(STORAGE).ok()?;
        return (!is_reserved_copy_file(storage_relative)).then_some(relative);
    }
    heads.contains_key(&relative).then_some(relative)
}

fn copy_incoming(
    files: &mut [IncomingFile],
    stage: &Directory,
    storage: &Directory,
    source: &Directory,
    local_root: Option<&Path>,
) -> Result<(), ImportError> {
    let mut buffer = vec![0; COPY_BUFFER_BYTES];
    // Both cursors keep their exact current parent for siblings. Do not let a
    // max-depth payload pin both ancestry chains alongside live store handles
    // and the two files being copied. The source only keeps a one-level prefix;
    // keep a wider destination prefix to reuse directories we just created.
    const SOURCE_PREFIX_LIMIT: usize = 1;
    const TARGET_PREFIX_LIMIT: usize = 8;
    let mut targets = PayloadParents::new(stage, 0)
        .with_storage(storage)
        .with_prefix_limit(TARGET_PREFIX_LIMIT);
    let mut sources = PayloadParents::new(source, usize::from(local_root.is_none()))
        .with_prefix_limit(SOURCE_PREFIX_LIMIT);
    for file in files {
        let (parent, leaf) = targets.enter(&file.to, true)?;
        let from = match local_root {
            None => &file.to,
            Some(root) => file
                .from
                .strip_prefix(root)
                .expect("standalone listing is relative to the repository"),
        };
        let (source_parent, source_leaf) = sources.enter(from, false)?;
        let opened = source_parent.read_file(source_leaf)?;
        if local_root.is_none() && opened.metadata()?.len() != file.length {
            return Err(BundleError::Mismatch(file.from.clone()).into());
        }
        let digest =
            copy_opened_hashed(opened, &file.from, file.length, parent, leaf, &mut buffer)?;
        if file.digest.is_some_and(|expected| expected != digest) {
            return Err(BundleError::Mismatch(file.from.clone()).into());
        }
        file.digest = Some(digest);
    }
    Ok(())
}

/// Adds to `target` the content `feed` reaches that it lacks.
#[tracing::instrument(level = "debug", skip_all)]
async fn add_content(
    target: &ContentStore,
    feed: &Feed<'_>,
    limits: ImportLimits,
) -> Result<(), ImportError> {
    match feed {
        Feed::Bundle {
            bundle,
            directory,
            manifest,
        } => {
            let list = directory.child(OsStr::new(CONTENT_LIST))?;
            let mut buffer = Vec::new();
            let opened = match directory.child(OsStr::new(CONTENT)) {
                Ok(opened) => opened,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // Keep reporting the missing content when the whole store
                    // is absent; never initialize anything in its place.
                    for index in 0..manifest.content_chunks.len() {
                        if let Some(entry) = read_bundle_content_chunk_at(
                            &list,
                            bundle,
                            manifest,
                            index,
                            &mut buffer,
                        )?
                        .first()
                        {
                            return Err(BundleError::MissingContent(ContentId::from_digest(
                                entry.id,
                            ))
                            .into());
                        }
                    }
                    return Err(error.into());
                }
                Err(error) => return Err(error.into()),
            };
            let source = BundleSource::open(&opened, bundle_content_directory(bundle))?;
            drop(opened);
            let mut adder = Adder::new(target, &source, limits);
            let (mut count, mut bytes) = (0_u64, 0_u64);
            let mut previous = None;
            for index in 0..manifest.content_chunks.len() {
                for entry in
                    read_bundle_content_chunk_at(&list, bundle, manifest, index, &mut buffer)?
                {
                    let id = ContentId::from_digest(entry.id);
                    if previous.replace(id).is_some_and(|last| last >= id) {
                        return Err(BundleError::ContentOrder(id).into());
                    }
                    count += 1;
                    bytes = bytes
                        .checked_add(entry.bytes)
                        .ok_or_else(|| BundleError::Mismatch(bundle.join(MANIFEST)))?;
                    adder.offer(id, Some(entry.bytes))?;
                }
            }
            adder.finish()?;
            if (count, bytes) != (manifest.content_count, manifest.content_bytes) {
                return Err(BundleError::Mismatch(bundle.join(MANIFEST)).into());
            }
        }
        Feed::Directory(directory) => {
            let pool = directory.open_store()?;
            let source = pool.content_store();
            let reader = RepositoryReader::new(&pool, &source);
            let head = directory.publications().read()?;
            let state = reader.envelope(head.envelope).await?.state;
            let roots = BTreeSet::from([reader.state(state).await?.required_content]);
            let mut merged = Merged::new(&ContentSetStore::new(&pool), &roots).await?;
            let mut adder = Adder::new(target, &source, limits);
            while let Some(id) = merged.next().await? {
                adder.offer(id, None)?;
            }
            adder.finish()?;
            drop((merged, source));
            pool.close()?;
        }
    }
    Ok(())
}

/// Copies content from `source` to `target` in batches, skipping what `target` holds.
struct Adder<'a> {
    target: &'a ContentStore,
    source: &'a ContentStore,
    limits: ImportLimits,
    offered: Vec<(ContentId, Option<u64>)>,
}

impl<'a> Adder<'a> {
    fn new(target: &'a ContentStore, source: &'a ContentStore, limits: ImportLimits) -> Self {
        Self {
            target,
            source,
            limits,
            offered: Vec::with_capacity(limits.batch_blobs),
        }
    }

    /// Adds `id`, which should be `length` bytes, unless `target` has it.
    fn offer(&mut self, id: ContentId, length: Option<u64>) -> Result<(), ImportError> {
        self.offered.push((id, length));
        if self.offered.len() >= self.limits.batch_blobs {
            self.flush()?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), ImportError> {
        self.flush()
    }

    fn flush(&mut self) -> Result<(), ImportError> {
        let ids = self.offered.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let present = self.target.prove_present_many(&ids)?;
        let mut batch: Vec<VerifiedContent> = Vec::new();
        let mut batch_bytes = 0;
        for (id, length) in self.offered.drain(..) {
            if let Some(_proof) = present.proof(id) {
                continue;
            }
            let missing = |error| -> ImportError {
                match error {
                    ContentStoreError::Missing(_) => BundleError::MissingContent(id).into(),
                    error => error.into(),
                }
            };
            let mismatch =
                || -> ImportError { BundleError::Mismatch(PathBuf::from(id.to_string())).into() };
            // A long blob is copied a chunk at a time rather than batched whole. The
            // stored length refuses a listing that disagrees before anything is copied;
            // the copy's own length is the one checked against the bytes.
            let stored = self.source.observe().logical_length(id).map_err(missing)?;
            if length.is_some_and(|length| length != stored) {
                return Err(mismatch());
            }
            if stored > CHUNKED_CONTENT_THRESHOLD {
                let copied = self.source.copy_to(id, self.target).map_err(missing)?;
                if length.is_some_and(|length| length != copied) {
                    return Err(mismatch());
                }
                continue;
            }
            let blob = self.source.get_verified(id).map_err(missing)?;
            if length.is_some_and(|length| length != blob.len() as u64) {
                return Err(mismatch());
            }
            batch_bytes += blob.len();
            batch.push(blob);
            if batch_bytes >= self.limits.batch_bytes {
                put_batch(self.target, &mut batch)?;
                batch_bytes = 0;
            }
        }
        put_batch(self.target, &mut batch)?;
        Ok(())
    }
}

/// Validates every distinct state the staged heads name against the staged store and
/// `content`.
#[tracing::instrument(level = "debug", skip_all)]
async fn validate_stage(
    storage: &Path,
    envelopes: BTreeSet<RepositoryEnvelopeId>,
    content: &ContentStore,
) -> Result<(), ImportError> {
    let pool = PackedObjectStore::open(storage)?;
    let objects = crate::structural_admission::AdmittedObjects::new(&pool)?;
    let reader = RepositoryReader::new(&objects, content);
    let mut states = BTreeSet::<RepositoryStateId>::new();
    for envelope in envelopes {
        let envelope = reader.envelope(envelope).await?;
        reader.validate_envelope_labels(&envelope).await?;
        states.insert(envelope.state);
    }
    for state in states {
        reader
            .validate_complete_mode(
                state,
                crate::repository_verify::CompleteValidation::Durable,
                |_| {},
            )
            .await?;
    }
    objects.finish().map_err(RepositoryPublicationError::from)?;
    drop(objects);
    pool.close()?;
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
