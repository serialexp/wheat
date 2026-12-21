//! Canonical local repository authority; YAML snapshots are never read or written.
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    path::{Path, PathBuf},
};
use wheat_core::{Repository, RevisionId, RevisionRecord, Tree};
use wheat_store::{
    ContentStore, FrontierIndex, ImmutableObjectStore, LocalPublicationStore, PackedObjectStore,
    RepositoryPublisher, RepositoryReader,
};

use crate::{
    sys::{self, EntryKind, verified_path},
    workspace_metadata::STORE_METADATA_FILE,
};

/// Every local store keeps its objects and content in one packed store under `storage/`.
pub struct LocalRepository {
    /// Counts the store's reads under `WHEAT_STORE_STATS`. Declared before `objects`, so
    /// it is dropped while the store is still open.
    pub counted: Option<crate::store_stats::Counted>,
    pub store_id: uuid::Uuid,
    pub objects: PackedObjectStore,
    pub content: ContentStore,
    pub heads: LocalPublicationStore,
    /// The labels' descendant frontiers, cached next to the store.
    pub frontiers: FrontierIndex,
}

/// The frontier index's file in a store; a cache the store can always rebuild.
const FRONTIER_INDEX_FILE: &str = "frontiers.sqlite";

/// The path history index's file in a store; a cache the store can always rebuild.
pub(crate) const PATH_HISTORY_INDEX_FILE: &str = "paths.sqlite";

/// The conflict index's file in a store; a cache the store can always rebuild.
pub(crate) const CONFLICT_INDEX_FILE: &str = "conflicts.sqlite";

pub fn content_store(root: &Path) -> Result<ContentStore> {
    let storage = storage_path(root, &checked_root(root)?)?;
    Ok(PackedObjectStore::open(storage)?.content_store())
}

/// Validates the store layout and returns its packed storage directory.
fn storage_path(root: &Path, directory: &File) -> Result<PathBuf> {
    if root.join(".wheat/repository.head").exists() || root.join(".wheat/repository.yaml").exists()
    {
        bail!(
            "embedded prototype Wheat repository detected at {}; discard it and re-import or re-initialize into a separate store",
            root.display()
        );
    }
    if sys::entry_kind_at(directory, STORE_METADATA_FILE)? != Some(EntryKind::Regular) {
        bail!("cannot open Wheat store: {}", root.display());
    }
    let storage = root.join("storage");
    ensure!(
        sys::entry_kind_at(directory, "repository.head")? == Some(EntryKind::Regular),
        "invalid Wheat store layout at {}",
        root.display()
    );
    let held_storage = optional_directory(directory, "storage")?
        .with_context(|| format!("invalid Wheat store layout at {}", root.display()))?;
    if let Some(packed) = optional_directory(&held_storage, "packed")? {
        for name in ["segments", "catalog"] {
            optional_directory(&packed, name)?;
        }
        for name in [
            "catalog.lock",
            "catalog-locator.sqlite3",
            "catalog-locator.sqlite3-wal",
            "catalog-locator.sqlite3-shm",
            "catalog-locator.sqlite3-journal",
        ] {
            verify_private_file(&packed, name)?;
        }
    }
    verified_path::verify_directory(directory, root)?;
    Ok(storage)
}

fn checked_root(root: &Path) -> Result<File> {
    sys::open_directory(root)
        .with_context(|| format!("open private Wheat store {}", root.display()))
}

fn optional_directory(parent: &File, name: &str) -> Result<Option<File>> {
    match sys::open_directory_at(parent, name) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| {
            format!("open Wheat store directory {name:?} without following links")
        }),
    }
}

pub(crate) fn checked_index_path(root: &Path, name: &str) -> Result<PathBuf> {
    checked_index_path_in(&checked_root(root)?, root, name)
}

fn checked_index_path_in(directory: &File, root: &Path, name: &str) -> Result<PathBuf> {
    // SQLite needs the pathname for future WAL/SHM access. Validate entries
    // from the held store directory before handing off to that private namespace.
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let entry = format!("{name}{suffix}");
        verify_private_file(directory, &entry)
            .with_context(|| format!("invalid Wheat store index entry {entry:?}"))?;
    }
    verified_path::verify_directory(directory, root)?;
    Ok(root.join(name))
}

fn verify_private_file(directory: &File, name: &str) -> Result<()> {
    ensure!(
        verified_path::absent_or_single_link_regular(directory, name)?,
        "invalid private Wheat store file {name:?}"
    );
    Ok(())
}

pub fn projection_path(root: &Path) -> Result<PathBuf> {
    let directory = checked_root(root)?;
    storage_path(root, &directory)?;
    if let Some(projections) = optional_directory(&directory, "projections")? {
        optional_directory(&projections, "git.git")?;
        verify_private_file(&projections, "git.git.lock")?;
    }
    verified_path::verify_directory(&directory, root)?;
    Ok(root.join("projections/git.git"))
}

#[tracing::instrument(name = "open_store", level = "debug", skip_all)]
pub fn open(root: &Path) -> Result<LocalRepository> {
    let directory = checked_root(root)?;
    let storage = storage_path(root, &directory)?;
    let index = checked_index_path_in(&directory, root, FRONTIER_INDEX_FILE)?;
    let store_id = crate::workspace_metadata::StoreMetadata::read(root)?.store_id;
    let (objects, counted) = if crate::store_stats::enabled() {
        let (objects, trace) = PackedObjectStore::open_traced(storage)?;
        (objects, Some(crate::store_stats::Counted::new(trace)))
    } else {
        (PackedObjectStore::open(storage)?, None)
    };
    let content = objects.content_store();
    Ok(LocalRepository {
        counted,
        store_id,
        objects,
        content,
        heads: LocalPublicationStore::new(root.join("repository.head")),
        frontiers: FrontierIndex::open(&index)?,
    })
}

/// Initializes a new store in `root`, an empty directory its creator made for it.
pub fn initialize(root: &Path) -> Result<()> {
    let directory = checked_root(root)?;
    if sys::read_open_directory(&directory)?
        .next()
        .transpose()?
        .is_some()
    {
        bail!("Wheat store destination is not empty: {}", root.display());
    }
    verified_path::verify_directory(&directory, root)?;
    let heads = LocalPublicationStore::new(root.join("repository.head"));
    let objects = PackedObjectStore::open(root.join("storage"))?;
    let content = objects.content_store();
    runtime()?.block_on(async {
        let publisher = RepositoryPublisher::new(&objects, &content, &heads);
        let repository = Repository::new(Tree::new());
        let base = repository.base_view().id;
        let closure = publisher.prepare(&repository).await?;
        let labels = wheat_core::ViewLabelManifestRecord::new([("main", base)])
            .map_err(wheat_store::ObjectStoreError::from)?;
        let envelope = publisher
            .prepare_envelope(closure.state.id, &labels)
            .await?;
        publisher.initialize_prepared_envelope(envelope).await
    })?;
    Ok(())
}

pub fn revision_with_edits(
    root: &Path,
    revision: RevisionId,
) -> Result<(
    RevisionRecord,
    Vec<(wheat_core::EditId, wheat_core::EditRecord)>,
)> {
    let storage = storage_path(root, &checked_root(root)?)?;
    let objects = PackedObjectStore::open(storage)?;
    read_revision_with_edits(&objects, &objects.content_store(), revision)
}

fn read_revision_with_edits<O: ImmutableObjectStore>(
    objects: &O,
    content: &ContentStore,
    revision_id: RevisionId,
) -> Result<(
    RevisionRecord,
    Vec<(wheat_core::EditId, wheat_core::EditRecord)>,
)> {
    let runtime = runtime()?;
    let reader = RepositoryReader::new(objects, content);
    Ok(runtime.block_on(async {
        let revision = reader.revision(revision_id).await?;
        let mut edits = Vec::with_capacity(revision.edits.len());
        for id in &revision.edits {
            edits.push((*id, reader.edit(*id).await?));
        }
        Ok::<_, wheat_store::RepositoryPublicationError>((revision, edits))
    })?)
}

pub fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_requires_packed_storage() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(STORE_METADATA_FILE), "").unwrap();
        std::fs::write(root.path().join("repository.head"), "head").unwrap();
        std::fs::create_dir(root.path().join("objects")).unwrap();
        let error = storage_path(root.path(), &checked_root(root.path()).unwrap()).unwrap_err();
        assert!(error.to_string().contains("invalid Wheat store layout"));

        std::fs::create_dir(root.path().join("storage")).unwrap();
        assert_eq!(
            storage_path(root.path(), &checked_root(root.path()).unwrap()).unwrap(),
            root.path().join("storage")
        );
    }
    #[cfg(unix)]
    #[test]
    fn projection_refuses_redirected_directory_and_lock() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let projections = root.path().join("projections");
        let sentinel = outside.path().join("sentinel");
        std::fs::write(&sentinel, b"keep").unwrap();
        std::fs::write(root.path().join(STORE_METADATA_FILE), "").unwrap();
        std::fs::write(root.path().join("repository.head"), "head").unwrap();
        std::fs::create_dir(root.path().join("storage")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &projections).unwrap();
        assert!(projection_path(root.path()).is_err());
        std::fs::remove_file(&projections).unwrap();
        std::fs::create_dir(&projections).unwrap();
        std::os::unix::fs::symlink(&sentinel, projections.join("git.git.lock")).unwrap();
        assert!(projection_path(root.path()).is_err());
        assert_eq!(std::fs::read(sentinel).unwrap(), b"keep");
    }
}
