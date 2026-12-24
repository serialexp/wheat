use std::{
    ffi::OsStr,
    fs,
    io::{self, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, stream};
use thiserror::Error;
use wheat_core::{CanonicalObjectError, CanonicalObjectKind, ObjectId, validate_canonical_object};

use crate::{Durability, PrivateDirectory, codec};

const MAX_BATCH_WORKERS: usize = 16;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ObjectKind {
    Tree = 1,
    Change = 2,
    Revision = 3,
    Application = 4,
    Conflict = 5,
    View = 6,
    ContentMapNode = 7,
    RepositoryState = 8,
    RevisionMapNode = 9,
    ApplicationMapNode = 10,
    ConflictSetNode = 11,
    ContentSetNode = 12,
    RetainedSetNode = 13,
    ViewLabelManifest = 14,
    RepositoryEnvelope = 15,
    Edit = 16,
    ChangeMapNode = 17,
    ViewLineageMapNode = 18,
    ProjectedCommitSetNode = 21,
    ChangeSetNode = 22,
    ChunkedTree = 23,
    DirectoryChunkNode = 24,
    HistoryMapNode = 25,
}

impl ObjectKind {
    /// The highest code a kind has; tables indexed by code are this long.
    pub const HIGHEST_CODE: u8 = Self::HistoryMapNode as u8;

    pub fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            1 => Self::Tree,
            2 => Self::Change,
            3 => Self::Revision,
            4 => Self::Application,
            5 => Self::Conflict,
            6 => Self::View,
            7 => Self::ContentMapNode,
            8 => Self::RepositoryState,
            9 => Self::RevisionMapNode,
            10 => Self::ApplicationMapNode,
            11 => Self::ConflictSetNode,
            12 => Self::ContentSetNode,
            13 => Self::RetainedSetNode,
            14 => Self::ViewLabelManifest,
            15 => Self::RepositoryEnvelope,
            16 => Self::Edit,
            17 => Self::ChangeMapNode,
            18 => Self::ViewLineageMapNode,
            21 => Self::ProjectedCommitSetNode,
            22 => Self::ChangeSetNode,
            23 => Self::ChunkedTree,
            24 => Self::DirectoryChunkNode,
            25 => Self::HistoryMapNode,
            _ => return None,
        })
    }
}

impl From<CanonicalObjectKind> for ObjectKind {
    fn from(value: CanonicalObjectKind) -> Self {
        match value {
            CanonicalObjectKind::Tree => Self::Tree,
            CanonicalObjectKind::Change => Self::Change,
            CanonicalObjectKind::Revision => Self::Revision,
            CanonicalObjectKind::Application => Self::Application,
            CanonicalObjectKind::Conflict => Self::Conflict,
            CanonicalObjectKind::View => Self::View,
            CanonicalObjectKind::ContentMapNode => Self::ContentMapNode,
            CanonicalObjectKind::RepositoryState => Self::RepositoryState,
            CanonicalObjectKind::RevisionMapNode => Self::RevisionMapNode,
            CanonicalObjectKind::ApplicationMapNode => Self::ApplicationMapNode,
            CanonicalObjectKind::ConflictSetNode => Self::ConflictSetNode,
            CanonicalObjectKind::ContentSetNode => Self::ContentSetNode,
            CanonicalObjectKind::RetainedSetNode => Self::RetainedSetNode,
            CanonicalObjectKind::ViewLabelManifest => Self::ViewLabelManifest,
            CanonicalObjectKind::RepositoryEnvelope => Self::RepositoryEnvelope,
            CanonicalObjectKind::Edit => Self::Edit,
            CanonicalObjectKind::ChangeMapNode => Self::ChangeMapNode,
            CanonicalObjectKind::ViewLineageMapNode => Self::ViewLineageMapNode,
            CanonicalObjectKind::ProjectedCommitSetNode => Self::ProjectedCommitSetNode,
            CanonicalObjectKind::ChangeSetNode => Self::ChangeSetNode,
            CanonicalObjectKind::ChunkedTree => Self::ChunkedTree,
            CanonicalObjectKind::DirectoryChunkNode => Self::DirectoryChunkNode,
            CanonicalObjectKind::HistoryMapNode => Self::HistoryMapNode,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredObject {
    pub id: ObjectId,
    pub kind: ObjectKind,
    /// Shared immutable storage keeps cache hits allocation-free.
    pub canonical_bytes: Bytes,
}

#[derive(Debug, Error)]
pub enum ObjectStoreError {
    #[error("object {0} is missing")]
    Missing(ObjectId),
    #[error("object {id} has kind {actual:?}, expected {expected:?}")]
    WrongKind {
        id: ObjectId,
        expected: ObjectKind,
        actual: ObjectKind,
    },
    #[error("object {expected} failed integrity verification (found {actual})")]
    Corrupt {
        expected: ObjectId,
        actual: ObjectId,
    },
    #[error("invalid Wheat object: {0}")]
    InvalidFormat(#[from] CanonicalObjectError),
    #[error("object {id} has an invalid physical envelope: {reason}")]
    InvalidEnvelope { id: ObjectId, reason: String },
    #[error("object {id} changed while it was being read")]
    Changed { id: ObjectId },
    #[error("immutable object storage integrity failure: {0}")]
    Integrity(String),
    #[error("immutable object backend failed: {0}")]
    Backend(String),
    #[error("immutable object store I/O failed")]
    Io(#[from] io::Error),
}

#[async_trait]
pub trait ImmutableObjectStore: Send + Sync {
    /// The write destination's structural authority, if any. A read-through
    /// overlay can forward this capability but cannot vouch for its own buffer.
    fn structural_publication_store(&self) -> Option<&dyn crate::StructuralPublicationStore> {
        None
    }

    async fn put_if_absent(
        &self,
        id: ObjectId,
        canonical_bytes: &[u8],
    ) -> Result<(), ObjectStoreError>;

    /// Durably stores a batch. Implementations may override this to parallelize
    /// backend work; successful completion has the same durability guarantee as
    /// awaiting every corresponding [`Self::put_if_absent`] call.
    async fn put_batch(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ObjectStoreError> {
        let concurrency = concurrency.clamp(1, MAX_BATCH_WORKERS);
        let results = stream::iter(
            objects
                .iter()
                .cloned()
                .map(|(id, bytes)| async move { self.put_if_absent(id, &bytes).await }),
        )
        .buffer_unordered(concurrency)
        .collect::<Vec<_>>()
        .await;
        results.into_iter().collect()
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError>;

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError>;

    /// Finalize any pending writes into a durable batch.
    ///
    /// Stores that buffer objects (e.g. into packed segments for upload to a
    /// remote object store) override this to seal and persist the buffer.
    /// The default implementation is a no-op.
    async fn seal(&self) -> Result<(), ObjectStoreError> {
        Ok(())
    }
}

// A store behind a reference or an `Arc` is a store, so a holder that owns its
// store handle (a batch, a stage, a walk) takes a borrowed store or a shared one alike.
#[async_trait]
impl<T: ImmutableObjectStore + ?Sized> ImmutableObjectStore for &T {
    fn structural_publication_store(&self) -> Option<&dyn crate::StructuralPublicationStore> {
        (**self).structural_publication_store()
    }

    async fn put_if_absent(
        &self,
        id: ObjectId,
        canonical_bytes: &[u8],
    ) -> Result<(), ObjectStoreError> {
        (**self).put_if_absent(id, canonical_bytes).await
    }

    async fn put_batch(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ObjectStoreError> {
        (**self).put_batch(objects, concurrency).await
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        (**self).get(id).await
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        (**self).exists_many(ids).await
    }

    async fn seal(&self) -> Result<(), ObjectStoreError> {
        (**self).seal().await
    }
}

#[async_trait]
impl<T: ImmutableObjectStore + ?Sized> ImmutableObjectStore for std::sync::Arc<T> {
    fn structural_publication_store(&self) -> Option<&dyn crate::StructuralPublicationStore> {
        (**self).structural_publication_store()
    }

    async fn put_if_absent(
        &self,
        id: ObjectId,
        canonical_bytes: &[u8],
    ) -> Result<(), ObjectStoreError> {
        (**self).put_if_absent(id, canonical_bytes).await
    }

    async fn put_batch(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ObjectStoreError> {
        (**self).put_batch(objects, concurrency).await
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        (**self).get(id).await
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        (**self).exists_many(ids).await
    }

    async fn seal(&self) -> Result<(), ObjectStoreError> {
        (**self).seal().await
    }
}

#[async_trait]
impl ImmutableObjectStore for Box<dyn ImmutableObjectStore> {
    fn structural_publication_store(&self) -> Option<&dyn crate::StructuralPublicationStore> {
        (**self).structural_publication_store()
    }

    async fn put_if_absent(
        &self,
        id: ObjectId,
        canonical_bytes: &[u8],
    ) -> Result<(), ObjectStoreError> {
        (**self).put_if_absent(id, canonical_bytes).await
    }

    async fn put_batch(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ObjectStoreError> {
        (**self).put_batch(objects, concurrency).await
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        (**self).get(id).await
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        (**self).exists_many(ids).await
    }

    async fn seal(&self) -> Result<(), ObjectStoreError> {
        (**self).seal().await
    }
}

#[derive(Clone, Debug)]
pub struct LooseObjectStore {
    root: PathBuf,
    held: Option<(Arc<PrivateDirectory>, std::ffi::OsString)>,
    durability: Durability,
}

impl LooseObjectStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_durability(root, Durability::Durable)
    }

    #[must_use]
    pub fn with_durability(root: impl Into<PathBuf>, durability: Durability) -> Self {
        Self {
            root: root.into(),
            held: None,
            durability,
        }
    }

    pub(crate) fn with_held_parent(
        root: PathBuf,
        parent: Arc<PrivateDirectory>,
        name: &OsStr,
        durability: Durability,
    ) -> Self {
        Self {
            root,
            held: Some((parent, name.to_owned())),
            durability,
        }
    }

    fn with_root<T>(
        &self,
        create: bool,
        use_root: impl FnOnce(&PrivateDirectory) -> T,
    ) -> io::Result<T> {
        Ok(use_root(&self.open_root(create)?))
    }

    fn open_root(&self, create: bool) -> io::Result<PrivateDirectory> {
        match &self.held {
            Some((parent, name)) if create => {
                parent.provision_child(name, self.durability == Durability::Durable)
            }
            Some((parent, name)) => parent.open_child(name),
            None if create && self.durability == Durability::Deferred => {
                PrivateDirectory::provision_without_sync(&self.root)
            }
            None => PrivateDirectory::open(&self.root, create),
        }
    }

    pub async fn put(&self, canonical_bytes: &[u8]) -> Result<ObjectId, ObjectStoreError> {
        validate_canonical_object(canonical_bytes)?;
        let id = ObjectId::of_canonical_bytes(canonical_bytes);
        self.put_if_absent(id, canonical_bytes).await?;
        Ok(id)
    }

    pub async fn get_kind(
        &self,
        id: ObjectId,
        expected: ObjectKind,
    ) -> Result<StoredObject, ObjectStoreError> {
        let object = self.get(id).await?;
        if object.kind != expected {
            return Err(ObjectStoreError::WrongKind {
                id,
                expected,
                actual: object.kind,
            });
        }
        Ok(object)
    }

    #[must_use]
    pub fn path(&self, id: ObjectId) -> PathBuf {
        let encoded = id.to_string();
        self.root.join(&encoded[..2]).join(&encoded[2..])
    }

    /// Synchronous verified read, for callers already holding a store lock.
    pub(crate) fn read_verified(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        Self::verify_bytes(id, self.read_existing(id)?)
    }

    /// IDs of every canonically named object file, sorted. Temporary files
    /// (dot-prefixed) and foreign names are ignored.
    pub(crate) fn list_ids(&self) -> Result<Vec<ObjectId>, ObjectStoreError> {
        let mut ids = Vec::new();
        let list = self.with_root(false, |root| {
            root.names(|shard, directory, _| {
                let prefix = shard.as_encoded_bytes();
                if !directory || prefix.len() != 2 || !prefix.iter().all(is_lower_hex) {
                    return Ok(());
                }
                let held_shard = root.open_child(shard)?;
                let mut encoded = [0; 64];
                encoded[..2].copy_from_slice(prefix);
                held_shard.names(|leaf, _, regular| {
                    let rest = leaf.as_encoded_bytes();
                    if regular && rest.len() == 62 && rest.iter().all(is_lower_hex) {
                        encoded[2..].copy_from_slice(rest);
                        let text = std::str::from_utf8(&encoded).expect("ASCII hex");
                        ids.push(text.parse::<ObjectId>().expect("validated object name"));
                    }
                    Ok(())
                })
            })
        });
        match list {
            Ok(result) => result?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        ids.sort_unstable();
        Ok(ids)
    }

    fn verify_bytes(
        id: ObjectId,
        canonical_bytes: Vec<u8>,
    ) -> Result<StoredObject, ObjectStoreError> {
        let actual = ObjectId::of_canonical_bytes(&canonical_bytes);
        if actual != id {
            return Err(ObjectStoreError::Corrupt {
                expected: id,
                actual,
            });
        }
        let kind = validate_canonical_object(&canonical_bytes)?.into();
        Ok(StoredObject {
            id,
            kind,
            canonical_bytes: canonical_bytes.into(),
        })
    }

    fn read_existing(&self, id: ObjectId) -> Result<Vec<u8>, ObjectStoreError> {
        Self::decode_file(id, self.open_existing(id)?)
    }

    /// Holds an object's file without reading it. [`Self::verify_file`] can then
    /// check it after a caller has released the lock it was selected under.
    pub(crate) fn open_existing(&self, id: ObjectId) -> Result<fs::File, ObjectStoreError> {
        let encoded = id.to_string();
        match self
            .with_root(false, |root| {
                root.open_child(OsStr::new(&encoded[..2]))?
                    .read_file(OsStr::new(&encoded[2..]))
            })
            .and_then(std::convert::identity)
        {
            Ok(file) => Ok(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(ObjectStoreError::Missing(id))
            }
            Err(error) => Err(ObjectStoreError::Io(error)),
        }
    }

    pub(crate) fn verify_file(
        id: ObjectId,
        file: fs::File,
    ) -> Result<StoredObject, ObjectStoreError> {
        Self::verify_bytes(id, Self::decode_file(id, file)?)
    }

    fn decode_file(id: ObjectId, mut file: fs::File) -> Result<Vec<u8>, ObjectStoreError> {
        let physical_length = file.metadata()?.len();
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        crate::packed::observe_loose_metadata_decode(physical_length);
        codec::read_envelope_file(&mut file, physical_length, codec::HARD_LOGICAL_RECORD_BYTES)
            .map_err(|error| match error {
                codec::EnvelopeFileError::Codec(error) => ObjectStoreError::InvalidEnvelope {
                    id,
                    reason: error.to_string(),
                },
                codec::EnvelopeFileError::Changed => ObjectStoreError::Changed { id },
                codec::EnvelopeFileError::Io(error) => ObjectStoreError::Io(error),
            })
    }

    fn verify_existing(
        file: fs::File,
        id: ObjectId,
        expected: &[u8],
    ) -> Result<(), ObjectStoreError> {
        let stored = Self::verify_file(id, file)?;
        if stored.canonical_bytes != expected {
            return Err(ObjectStoreError::Corrupt {
                expected: id,
                actual: ObjectId::of_canonical_bytes(&stored.canonical_bytes),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl ImmutableObjectStore for LooseObjectStore {
    fn structural_publication_store(&self) -> Option<&dyn crate::StructuralPublicationStore> {
        (self.durability == Durability::Durable).then_some(self)
    }

    async fn put_if_absent(
        &self,
        id: ObjectId,
        canonical_bytes: &[u8],
    ) -> Result<(), ObjectStoreError> {
        validate_canonical_object(canonical_bytes)?;
        let actual = ObjectId::of_canonical_bytes(canonical_bytes);
        if actual != id {
            return Err(ObjectStoreError::Corrupt {
                expected: id,
                actual,
            });
        }

        let encoded = id.to_string();
        let parent = self.with_root(true, |root| {
            root.provision_child(
                OsStr::new(&encoded[..2]),
                self.durability == Durability::Durable,
            )
        })??;
        let leaf = OsStr::new(&encoded[2..]);
        let temp = temporary_leaf(id);
        let temp = OsStr::new(&temp);
        let body = codec::encode_envelope(canonical_bytes)
            .map_err(|error| ObjectStoreError::Backend(error.to_string()))?;
        let mut file = parent.create_file(temp)?;
        let result = (|| -> Result<(), ObjectStoreError> {
            file.write_all(&body)?;
            self.durability.sync_file(&file)?;
            let incumbent = match parent.install(temp, leaf) {
                Ok(()) => None,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    match parent.read_file(leaf) {
                        Ok(existing) => {
                            Self::verify_existing(existing.try_clone()?, id, canonical_bytes)?;
                            parent.unlink(temp)?;
                            Some(existing)
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            parent.install(temp, leaf)?;
                            None
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                Err(error) => return Err(error.into()),
            };
            if self.durability == Durability::Durable {
                if let Some(incumbent) = incumbent.as_ref() {
                    let barrier = crate::PublicationBarrier::new(
                        "store.loose-structure.observed",
                        incumbent,
                    )?;
                    barrier.sync_witness_file()?;
                    barrier.sync_private_ancestors(&parent)?;
                    barrier.finish()?.acknowledge();
                } else {
                    parent.sync()?;
                    #[cfg(target_os = "macos")]
                    crate::durability::full_sync(&file)?;
                }
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = parent.unlink(temp);
        }
        result
    }

    async fn put_batch(
        &self,
        objects: &[(ObjectId, Vec<u8>)],
        concurrency: usize,
    ) -> Result<(), ObjectStoreError> {
        // Loose writes perform blocking filesystem I/O; polling async futures on
        // one thread cannot overlap their fsync waits. Borrow bounded batches
        // into scoped workers and join every worker before acknowledging flush.
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let handles = (0..concurrency.clamp(1, MAX_BATCH_WORKERS).min(objects.len()))
                .map(|_| {
                    scope.spawn(|| {
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some((id, bytes)) = objects.get(index) else {
                                return Ok(());
                            };
                            futures::executor::block_on(self.put_if_absent(*id, bytes))?;
                        }
                    })
                })
                .collect::<Vec<_>>();
            let mut result = Ok(());
            for handle in handles {
                let outcome = handle.join().unwrap_or_else(|_| {
                    Err(ObjectStoreError::Backend(
                        "loose batch worker panicked".into(),
                    ))
                });
                if result.is_ok() {
                    result = outcome;
                }
            }
            result
        })
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        Self::verify_bytes(id, self.read_existing(id)?)
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        let mut results = Vec::with_capacity(ids.len());
        for id in ids {
            results.push(match self.get(*id).await {
                Ok(_) => true,
                Err(ObjectStoreError::Missing(_)) => false,
                Err(error) => return Err(error),
            });
        }
        Ok(results)
    }
}

fn temporary_leaf(id: ObjectId) -> String {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!(".{id}.{}.{}.tmp", std::process::id(), sequence)
}

fn is_lower_hex(byte: &u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "loose_publication_tests.rs"]
mod publication_tests;
#[path = "loose_structural_admission.rs"]
mod structural_admission;
