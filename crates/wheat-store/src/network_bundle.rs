//! A fork network exported as a bundle: its structure apart from its content.
//!
//! ```text
//! <bundle>/
//!   bundle.manifest                      BundleManifestV1, written last
//!   structure/storage/                   the network's packed store, as copied
//!   structure/heads/<repository>/repository.head
//!   content.list/<n>                     BundleContentChunkV1: the content IDs the
//!                                        heads reach, in order, with their lengths
//!   content/                             a packed store holding that content
//! ```
//!
//! A host whose content is already shared (Gothab's blob store) moves only the
//! structure. Exporting takes two steps so a server can hold the network still for the
//! first only: [`RepositoriesDirectory::export_network`] copies the structure, which
//! must not change meanwhile, and [`StructureExport::finish`] lists and copies the
//! content (immutable, so nothing is held for it), validates every head against the
//! copy, and installs the bundle. The bundle is built in a hidden stage beside its
//! destination and renamed into place, so one with a manifest is complete.

use std::{
    cmp::Reverse,
    collections::{BTreeSet, BinaryHeap},
    ffi::OsStr,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
};

use thiserror::Error;
use uuid::Uuid;
use wheat_core::{
    BundleFileRecord, BundleManifestRecord, CHUNKED_CONTENT_THRESHOLD, ContentId, ContentSetId,
    InventoryRecord, MAX_PUBLISH_RECEIPTS, PUBLISH_RECEIPT_ENCODED_SIZE,
    REPOSITORY_HEAD_ENCODED_SIZE, RepositoryStateId, StoreRecordError, VerifiedContent,
    decode_bundle_content_chunk, decode_bundle_manifest, decode_repository_head,
    encode_bundle_content_chunk, encode_bundle_manifest,
};

use crate::{
    CollectionError, ContentSetCursor, ContentSetStore, ContentStore, ContentStoreError,
    ObjectStoreError, PackedObjectStore, PendingRepository, PublicationError,
    RepositoriesDirectory, RepositoryDirectory, RepositoryDirectoryError, RepositoryHead,
    RepositoryPublicationError, RepositoryReader,
    directory_fs::Directory,
    durability::{MAX_STAGE_DIRECTORY_DEPTH, check_stage_depth},
    packed::{
        bundle_source::BundleSource,
        files::{StoreFile, classify},
    },
    repositories_directory::{HEAD_FILE, HEADS},
    repository_directory::{CopiedStorageHandles, OwnedCopyStorage},
};

pub(crate) const MANIFEST: &str = "bundle.manifest";
pub(crate) const STRUCTURE: &str = "structure";
pub(crate) const STORAGE: &str = "storage";
pub(crate) const CONTENT_LIST: &str = "content.list";
pub(crate) const CONTENT: &str = "content";
pub(crate) const COPY_BUFFER_BYTES: usize = 1 << 20;
// V1 decoders materialize these records. Keep the producer and the import
// boundary on the same hard limits; normal list chunks are much smaller.
const MAX_CHUNK_ENTRIES: usize = 1_000_000;
const MAX_CHUNK_BYTES: u64 = 4 + 2 + 4 + MAX_CHUNK_ENTRIES as u64 * (32 + 8);
const MAX_MANIFEST_BYTES: u64 = 256 << 20;
/// Writers for a batch of content.
pub(crate) const WRITE_CONCURRENCY: usize = 8;

/// How [`StructureExport::finish_with`] batches its work, which bounds its memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExportLimits {
    /// Content IDs in a chunk of the list.
    pub chunk_entries: usize,
    /// Content read before it is written to the bundle: at most this many bytes (one
    /// blob may go over) ...
    pub batch_bytes: usize,
    /// ... and this many blobs.
    pub batch_blobs: usize,
}

impl Default for ExportLimits {
    fn default() -> Self {
        Self {
            // 640 KiB of list entries.
            chunk_entries: 16_384,
            batch_bytes: 64 << 20,
            batch_blobs: 4096,
        }
    }
}

#[derive(Debug, Error)]
pub enum BundleError {
    #[error("there is no network {0}")]
    Missing(Uuid),
    #[error(transparent)]
    Directory(#[from] RepositoryDirectoryError),
    #[error("bundle I/O failed")]
    Io(#[from] io::Error),
    #[error("bundle record is invalid")]
    Record(#[from] StoreRecordError),
    #[error("reading a head failed")]
    Head(#[from] PublicationError),
    #[error("object storage failed")]
    Objects(#[from] ObjectStoreError),
    #[error("content storage failed")]
    Content(#[from] ContentStoreError),
    #[error("reading a content set failed")]
    Collection(#[from] CollectionError),
    #[error("a head is invalid")]
    Repository(#[from] RepositoryPublicationError),
    #[error("a head reaches content {0} that the source does not hold")]
    MissingContent(ContentId),
    #[error("a content set lists {0} out of order")]
    ContentOrder(ContentId),
    #[error("{} changed after it was copied", .0.display())]
    Changed(PathBuf),
    #[error("{} is not what the manifest lists", .0.display())]
    Mismatch(PathBuf),
}

impl RepositoriesDirectory {
    /// Starts exporting `network` to the new directory `destination`: copies its
    /// structure (store files and every head) into a stage. The network must not
    /// change until this returns; `Registry::quiesce` holds it in a server, and the
    /// hold can end then.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn export_network(
        &self,
        network: Uuid,
        destination: impl Into<PathBuf>,
    ) -> Result<StructureExport, BundleError> {
        let directory = self.network(network);
        let source = match Directory::open(directory.root()) {
            Ok(source) => source,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(BundleError::Missing(network));
            }
            Err(error) => return Err(error.into()),
        };
        let pending = RepositoryDirectory::new(destination).begin_create()?;
        let copied = CopiedStorageHandles::create_export(&pending)?;
        let structure = copied.export_root();
        let storage = copied.storage();
        let repositories = directory.repositories()?;
        let mut files = Vec::new();
        let mut buffer = vec![0; COPY_BUFFER_BYTES];
        let mut parents = PayloadParents::new(structure, 1).with_storage(storage);
        let mut sources = PayloadParents::new(&source, 0).with_prefix_limit(4);
        for file in directory.files()? {
            let (parent, leaf) = parents.enter(&file.path, true)?;
            let (source_parent, source_leaf) = sources.enter(&file.path, false)?;
            let opened = source_parent.read_file(source_leaf)?;
            let digest =
                copy_opened_hashed(opened, &file.path, file.len, parent, leaf, &mut buffer)?;
            files.push(BundleFileRecord {
                path: portable(&file.path)?,
                length: file.len,
                digest,
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(StructureExport {
            pending,
            copied,
            network,
            repositories,
            files,
        })
    }
}

/// A bundle whose structure is copied; see [`RepositoriesDirectory::export_network`].
/// Dropping it removes the stage.
#[derive(Debug)]
pub struct StructureExport {
    pending: PendingRepository,
    copied: CopiedStorageHandles,
    network: Uuid,
    repositories: Vec<Uuid>,
    files: Vec<BundleFileRecord>,
}

impl StructureExport {
    /// The structure's files, with the digests of the bytes copied.
    #[must_use]
    pub fn files(&self) -> &[BundleFileRecord] {
        &self.files
    }

    /// Lists the content the copied heads reach, copies it from `content` (where the
    /// network's content is read from), validates every distinct state against the
    /// copy, writes the manifest and installs the bundle. Returns the manifest.
    ///
    /// It reads only the stage and `content`, which never changes once written, so a
    /// server need not hold the network. Reads and writes are blocking: call it from
    /// a thread that may block.
    pub async fn finish(self, content: &ContentStore) -> Result<BundleManifestRecord, BundleError> {
        self.finish_with(content, ExportLimits::default()).await
    }

    /// [`Self::finish`] with `limits`.
    ///
    /// # Panics
    /// Panics if a limit is zero.
    pub async fn finish_with(
        self,
        content: &ContentStore,
        limits: ExportLimits,
    ) -> Result<BundleManifestRecord, BundleError> {
        assert!(
            limits.chunk_entries != 0 && limits.batch_bytes != 0 && limits.batch_blobs != 0,
            "export limits must be nonzero"
        );
        let Self {
            mut pending,
            copied,
            network,
            repositories,
            files,
        } = self;
        let stage = pending.verified_directory()?.root();
        let stage_handle = pending.stage_handle();
        let copied = copied.bind(&pending)?;
        let structure = copied.root();
        let storage = copied.storage();
        PackedObjectStore::reconstruct_staged_locator(
            &copied,
            files.iter().filter_map(|file| {
                Path::new(&file.path)
                    .strip_prefix(STORAGE)
                    .ok()
                    .map(|relative| (relative, file.length, file.digest))
            }),
        )?;
        let list = create_child(stage_handle, CONTENT_LIST)?;
        let target = create_child(stage_handle, CONTENT)?;
        let content_path = stage.join(CONTENT);
        let listing = copy_content(
            &copied,
            &content_path,
            &list,
            &repositories,
            content,
            limits,
        )
        .await?;

        pending.verified_directory()?;
        copied.verify()?;
        verify_child(stage_handle, CONTENT, &target)?;
        validate(&copied, &target, content_path, &listing.states).await?;

        // Opening the stores left files only a running store needs; they are not part
        // of the bundle, and what was listed must still be what is there.
        remove_skipped(storage, 2)?;
        remove_skipped(&target, 1)?;
        let mut buffer = vec![0; COPY_BUFFER_BYTES];
        let mut parents = PayloadParents::new(structure, 1).with_storage(storage);
        for file in &files {
            let (parent, leaf) = parents.enter(Path::new(&file.path), false)?;
            if hash_file(parent.read_file(leaf)?, &mut buffer)? != (file.length, file.digest) {
                return Err(BundleError::Changed(PathBuf::from(&file.path)));
            }
        }

        let manifest = BundleManifestRecord {
            network,
            repositories,
            files,
            content_count: listing.count,
            content_bytes: listing.bytes,
            content_chunks: listing.chunks,
        };
        pending.verified_directory()?;
        copied.verify()?;
        verify_child(stage_handle, CONTENT, &target)?;
        verify_child(stage_handle, CONTENT_LIST, &list)?;
        let encoded = encode_bundle_manifest(&manifest)?;
        check_bundle_record_size(encoded.len(), MAX_MANIFEST_BYTES)?;
        write_new(stage_handle, OsStr::new(MANIFEST), &encoded)?;
        pending.sync_stage()?;
        copied.verify()?;
        drop(copied);
        pending.install()?;
        pending.sync_parent()?;
        Ok(manifest)
    }
}

/// What listing and copying the content found.
struct Listing {
    states: BTreeSet<RepositoryStateId>,
    count: u64,
    bytes: u64,
    chunks: Vec<[u8; 32]>,
}

/// Writes `content.list` and the bundle's content store: every blob any copied head's
/// state lists in `required_content`, once, in ID order.
#[tracing::instrument(level = "debug", skip_all)]
async fn copy_content(
    copied: &OwnedCopyStorage<'_>,
    content_path: &Path,
    list: &Directory,
    repositories: &[Uuid],
    source: &ContentStore,
    limits: ExportLimits,
) -> Result<Listing, BundleError> {
    // Keep the structure reader and the deferred content writer disjoint.
    // The merged ID stream is fixed-width, operation-private scratch, not a
    // wire or durable record. One fd and bounded buffers replace a live store.
    let ids = tempfile::tempfile()?;
    let mut ids = BufWriter::new(ids);
    let states = list_required_content(copied, repositories, &mut ids).await?;
    ids.flush()?;
    let mut ids = ids.into_inner().map_err(|error| error.into_error())?;
    ids.rewind()?;
    let mut ids = BufReader::new(ids);

    let bundle = PackedObjectStore::open_deferred(content_path)?;
    let target = bundle.content_store();
    let mut listing = Listing {
        states,
        count: 0,
        bytes: 0,
        chunks: Vec::new(),
    };
    let chunk_entries = limits.chunk_entries.min(MAX_CHUNK_ENTRIES);
    let mut chunk = Vec::with_capacity(chunk_entries);
    let mut batch: Vec<VerifiedContent> = Vec::new();
    let mut batch_bytes = 0;
    while let Some(id) = read_spooled_content_id(&mut ids)? {
        let missing = |error| match error {
            ContentStoreError::Missing(_) => BundleError::MissingContent(id),
            error => error.into(),
        };
        // A long blob is copied a chunk at a time rather than batched whole.
        let length =
            if source.observe().logical_length(id).map_err(missing)? > CHUNKED_CONTENT_THRESHOLD {
                source.copy_to(id, &target).map_err(missing)?
            } else {
                let blob = source.get_verified(id).map_err(missing)?;
                let length = blob.len();
                batch_bytes += length;
                batch.push(blob);
                if batch_bytes >= limits.batch_bytes || batch.len() >= limits.batch_blobs {
                    put_batch(&target, &mut batch)?;
                    batch_bytes = 0;
                }
                length as u64
            };
        chunk.push(InventoryRecord {
            id: *id.as_bytes(),
            bytes: length,
        });
        listing.count += 1;
        listing.bytes += length;
        if chunk.len() == chunk_entries {
            listing
                .chunks
                .push(write_chunk(list, listing.chunks.len(), &chunk)?);
            chunk.clear();
        }
    }
    put_batch(&target, &mut batch)?;
    if !chunk.is_empty() {
        listing
            .chunks
            .push(write_chunk(list, listing.chunks.len(), &chunk)?);
    }
    drop(target);
    // Closing a deferred store publishes what it wrote ahead into its segments.
    bundle.close()?;
    Ok(listing)
}

async fn list_required_content(
    copied: &OwnedCopyStorage<'_>,
    repositories: &[Uuid],
    ids: &mut impl Write,
) -> Result<BTreeSet<RepositoryStateId>, BundleError> {
    copied.verify()?;
    let structure = copied.root();
    let pool = PackedObjectStore::open(copied.path())?;
    let pool_content = pool.content_store();
    let reader = RepositoryReader::new(&pool, &pool_content);
    let mut states = BTreeSet::new();
    let mut roots = BTreeSet::new();
    if !repositories.is_empty() {
        let heads = structure.child(OsStr::new(HEADS))?;
        let mut head_bytes = Vec::new();
        for repository in repositories {
            let head = read_stage_head(&heads, *repository, &mut head_bytes)?;
            let state = reader.envelope(head.envelope).await?.state;
            if states.insert(state) {
                roots.insert(reader.state(state).await?.required_content);
            }
        }
    }
    let mut merged = Merged::new(&ContentSetStore::new(&pool), &roots).await?;
    while let Some(id) = merged.next().await? {
        ids.write_all(id.as_bytes())?;
    }
    drop(pool_content);
    pool.close()?;
    Ok(states)
}

/// EOF is valid only between IDs; a short scratch read cannot hide a blob.
fn read_spooled_content_id(ids: &mut impl Read) -> io::Result<Option<ContentId>> {
    let mut digest = [0; 32];
    if ids.read(&mut digest[..1])? == 0 {
        return Ok(None);
    }
    ids.read_exact(&mut digest[1..])?;
    Ok(Some(ContentId::from_digest(digest)))
}

pub(crate) fn put_batch(
    target: &ContentStore,
    batch: &mut Vec<VerifiedContent>,
) -> Result<(), BundleError> {
    let blobs = batch
        .iter()
        .map(VerifiedContent::borrowed)
        .collect::<Vec<_>>();
    target.put_many(&blobs, WRITE_CONCURRENCY)?;
    batch.clear();
    Ok(())
}

fn write_chunk(
    list: &Directory,
    index: usize,
    chunk: &[InventoryRecord],
) -> Result<[u8; 32], BundleError> {
    let bytes = encode_bundle_content_chunk(chunk.iter().copied())?;
    write_new(list, OsStr::new(&format!("{index:06}")), &bytes)?;
    Ok(*blake3::hash(&bytes).as_bytes())
}

/// Validates each of `states` against the staged structure and the staged content.
#[tracing::instrument(level = "debug", skip_all)]
async fn validate(
    copied: &OwnedCopyStorage<'_>,
    content: &Directory,
    content_path: PathBuf,
    states: &BTreeSet<RepositoryStateId>,
) -> Result<(), BundleError> {
    // Validate what import will actually read from the finalized content
    // store, without opening a second locator, writer, or recovery session.
    let store = BundleSource::open_for_validation(content, content_path)?;
    copied.verify()?;
    let pool = PackedObjectStore::open(copied.path())?;
    let reader = RepositoryReader::new(&pool, &store);
    for state in states {
        reader.validate_complete(*state).await?;
    }
    drop(store);
    pool.close()?;
    Ok(())
}

/// An isolated stage has no concurrent publisher, so it needs no head lock.
pub(crate) fn read_stage_head(
    heads: &Directory,
    repository: Uuid,
    bytes: &mut Vec<u8>,
) -> Result<RepositoryHead, PublicationError> {
    let mut name = Uuid::encode_buffer();
    let opened = heads
        .child(OsStr::new(repository.simple().encode_lower(&mut name)))
        .and_then(|directory| directory.read_file(OsStr::new(HEAD_FILE)));
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(PublicationError::Missing);
        }
        Err(error) => return Err(error.into()),
    };
    // Bound reads before decoding since an imported head comes from outside the store.
    const MAX_HEAD_BYTES: u64 =
        (REPOSITORY_HEAD_ENCODED_SIZE + MAX_PUBLISH_RECEIPTS * PUBLISH_RECEIPT_ENCODED_SIZE) as u64;
    bytes.clear();
    file.take(MAX_HEAD_BYTES + 1).read_to_end(bytes)?;
    if bytes.len() as u64 > MAX_HEAD_BYTES {
        return Err(PublicationError::CorruptHead);
    }
    let head = decode_repository_head(bytes).map_err(|_| PublicationError::CorruptHead)?;
    Ok(RepositoryHead {
        generation: head.generation,
        envelope: head.envelope,
    })
}

/// The sorted union of content sets, read through one cursor each.
pub(crate) struct Merged<'a> {
    cursors: Vec<ContentSetCursor<'a, PackedObjectStore>>,
    next: BinaryHeap<Reverse<(ContentId, usize)>>,
    last: Option<ContentId>,
}

impl<'a> Merged<'a> {
    pub(crate) async fn new(
        sets: &ContentSetStore<'a, PackedObjectStore>,
        roots: &BTreeSet<ContentSetId>,
    ) -> Result<Self, BundleError> {
        let mut merged = Self {
            cursors: Vec::with_capacity(roots.len()),
            next: BinaryHeap::with_capacity(roots.len()),
            last: None,
        };
        for root in roots {
            let mut cursor = sets.cursor(*root).await?;
            if let Some(first) = cursor.next().await? {
                merged.next.push(Reverse((first, merged.cursors.len())));
            }
            merged.cursors.push(cursor);
        }
        Ok(merged)
    }

    /// The next content ID not yet returned; an ID two sets hold comes once. A set
    /// that does not list its IDs in order is refused.
    pub(crate) async fn next(&mut self) -> Result<Option<ContentId>, BundleError> {
        while let Some(Reverse((id, index))) = self.next.pop() {
            if let Some(following) = self.cursors[index].next().await? {
                if following <= id {
                    return Err(BundleError::ContentOrder(following));
                }
                self.next.push(Reverse((following, index)));
            }
            if self.last != Some(id) {
                self.last = Some(id);
                return Ok(Some(id));
            }
        }
        Ok(None)
    }
}

/// The manifest of the bundle at `bundle`.
pub fn read_bundle_manifest(bundle: &Path) -> Result<BundleManifestRecord, BundleError> {
    Ok(decode_bundle_manifest(&fs::read(bundle.join(MANIFEST))?)?)
}

pub(crate) fn read_bundle_manifest_at(
    bundle: &Directory,
) -> Result<BundleManifestRecord, BundleError> {
    let mut bytes = Vec::new();
    read_bundle_record(bundle, MANIFEST, MAX_MANIFEST_BYTES, &mut bytes)?;
    Ok(decode_bundle_manifest(&bytes)?)
}

fn read_bundle_record(
    directory: &Directory,
    name: &str,
    max: u64,
    bytes: &mut Vec<u8>,
) -> io::Result<()> {
    bytes.clear();
    let file = directory.read_file(OsStr::new(name))?;
    // Refuse a known oversized file before allocating, and bound the actual
    // read too in case its size changes after opening.
    if file.metadata()?.len() > max {
        return Err(oversized_bundle_record());
    }
    file.take(max + 1).read_to_end(bytes)?;
    check_bundle_record_size(bytes.len(), max)
}

fn check_bundle_record_size(length: usize, max: u64) -> io::Result<()> {
    if length as u64 > max {
        return Err(oversized_bundle_record());
    }
    Ok(())
}

fn oversized_bundle_record() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "bundle record exceeds its size limit",
    )
}

/// Chunk `index` of the content list of the bundle at `bundle`, which `manifest`
/// describes: its bytes must be the digest the manifest names.
pub fn read_bundle_content_chunk(
    bundle: &Path,
    manifest: &BundleManifestRecord,
    index: usize,
) -> Result<Vec<InventoryRecord>, BundleError> {
    let path = bundle.join(CONTENT_LIST).join(format!("{index:06}"));
    let bytes = fs::read(&path)?;
    decode_content_chunk(&bytes, manifest, index, || path)
}

pub(crate) fn read_bundle_content_chunk_at(
    list: &Directory,
    bundle: &Path,
    manifest: &BundleManifestRecord,
    index: usize,
    bytes: &mut Vec<u8>,
) -> Result<Vec<InventoryRecord>, BundleError> {
    let name = format!("{index:06}");
    read_bundle_record(list, &name, MAX_CHUNK_BYTES, bytes)?;
    decode_content_chunk(bytes, manifest, index, || {
        bundle.join(CONTENT_LIST).join(name)
    })
}

fn decode_content_chunk(
    bytes: &[u8],
    manifest: &BundleManifestRecord,
    index: usize,
    path: impl FnOnce() -> PathBuf,
) -> Result<Vec<InventoryRecord>, BundleError> {
    if manifest.content_chunks.get(index) != Some(blake3::hash(bytes).as_bytes()) {
        return Err(BundleError::Mismatch(path()));
    }
    Ok(decode_bundle_content_chunk(bytes)?)
}

/// The bundle's packed content store, to be opened by whoever reads the content.
#[must_use]
pub fn bundle_content_directory(bundle: &Path) -> PathBuf {
    bundle.join(CONTENT)
}

/// The directory holding the bundle's structure files.
#[must_use]
pub fn bundle_structure_directory(bundle: &Path) -> PathBuf {
    bundle.join(STRUCTURE)
}

/// `path` with `/` separators, as the manifest keeps it.
fn portable(path: &Path) -> Result<String, BundleError> {
    path.components()
        .map(|component| {
            component.as_os_str().to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "a store path is not UTF-8").into()
            })
        })
        .collect::<Result<Vec<_>, BundleError>>()
        .map(|parts| parts.join("/"))
}

/// Copies exactly `len` bytes from a held source to the new target leaf, returning their digest.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn copy_opened_hashed(
    file: File,
    source: &Path,
    len: u64,
    parent: &Directory,
    leaf: &OsStr,
    buffer: &mut [u8],
) -> Result<[u8; 32], BundleError> {
    let mut reader = file.take(len);
    let mut writer = parent.create_file(leaf)?;
    let mut hasher = blake3::Hasher::new();
    let mut copied = 0_u64;
    loop {
        let read = reader.read(buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        writer.write_all(&buffer[..read])?;
        copied += read as u64;
    }
    if copied != len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("{} shrank while it was copied", source.display()),
        )
        .into());
    }
    Ok(*hasher.finalize().as_bytes())
}

/// The length and digest of a file opened relative to the held stage.
fn hash_file(mut file: File, buffer: &mut [u8]) -> Result<(u64, [u8; 32]), BundleError> {
    let mut hasher = blake3::Hasher::new();
    let mut length = 0_u64;
    loop {
        let read = file.read(buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        length += read as u64;
    }
    Ok((length, *hasher.finalize().as_bytes()))
}

fn write_new(parent: &Directory, leaf: &OsStr, bytes: &[u8]) -> Result<(), BundleError> {
    let mut file = parent.create_file(leaf)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Creates a stage directory exclusively. The terminal stage sync persists it.
pub(crate) fn create_child(parent: &Directory, name: &str) -> io::Result<Directory> {
    let name = OsStr::new(name);
    parent.mkdir(name)?;
    parent.child(name)
}

/// Checks a held stage child before handing its pathname to a packed backend,
/// or before publishing the stage. The namespace must remain stable during the
/// backend handoff; this check does not pin a pathname for that backend.
pub(crate) fn verify_child(parent: &Directory, name: &str, held: &Directory) -> io::Result<()> {
    if !parent.matches(OsStr::new(name), held)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "stage payload directory was replaced",
        ));
    }
    Ok(())
}

/// A depth-bounded directory cursor for sorted payload paths. Siblings reuse
/// their held parent; moving to a new subtree opens only its new suffix. No
/// descriptor cache grows with the number of directories in the bundle.
pub(crate) struct PayloadParents<'a> {
    root: &'a Directory,
    root_depth: usize,
    storage: Option<&'a Directory>,
    under_storage: bool,
    path: PathBuf,
    children: Vec<Directory>,
    prefix_limit: usize,
    deep_parent: Option<Directory>,
}

impl<'a> PayloadParents<'a> {
    pub(crate) fn new(root: &'a Directory, root_depth: usize) -> Self {
        Self {
            root,
            root_depth,
            storage: None,
            under_storage: false,
            path: PathBuf::new(),
            children: Vec::new(),
            prefix_limit: MAX_STAGE_DIRECTORY_DEPTH - root_depth,
            deep_parent: None,
        }
    }

    /// Keep a shallow prefix plus the active parent when a copy holds two cursors.
    pub(crate) fn with_prefix_limit(mut self, limit: usize) -> Self {
        self.prefix_limit = self.prefix_limit.min(limit);
        self
    }

    /// Route copies of storage through the same handle used to authenticate the
    /// packed backend handoff, without reopening it under the stage pathname.
    pub(crate) fn with_storage(mut self, storage: &'a Directory) -> Self {
        self.storage = Some(storage);
        self
    }

    pub(crate) fn enter<'p>(
        &mut self,
        path: &'p Path,
        create: bool,
    ) -> io::Result<(&Directory, &'p OsStr)> {
        let (root, path, under_storage) = match self.storage.zip(path.strip_prefix(STORAGE).ok()) {
            Some((storage, relative)) => (storage, relative, true),
            None => (self.root, path, false),
        };
        if self.under_storage != under_storage {
            self.children.clear();
            self.deep_parent = None;
            self.path.clear();
            self.under_storage = under_storage;
        }
        let leaf = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = path.parent().expect("a file with a leaf has a parent path");
        if parent != self.path {
            let common = self
                .path
                .iter()
                .zip(parent)
                .take_while(|(a, b)| a == b)
                .count();
            self.children.truncate(common);
            self.deep_parent = None;
            let root_depth = self.root_depth + usize::from(under_storage);
            for (depth, part) in parent.iter().enumerate().skip(self.children.len()) {
                check_stage_depth(root_depth + depth + 1)?;
                let directory = self.current(root);
                let child = match directory.child(part) {
                    Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                        // This is an isolated stage, with no competing creator and
                        // one terminal durability barrier instead of one per mkdir.
                        directory.mkdir(part)?;
                        directory.child(part)?
                    }
                    child => child?,
                };
                if depth < self.prefix_limit {
                    self.children.push(child);
                } else {
                    self.deep_parent = Some(child);
                }
            }
            self.path.clear();
            self.path.push(parent);
        }
        Ok((self.current(root), leaf))
    }

    fn current<'d>(&'d self, root: &'d Directory) -> &'d Directory {
        self.deep_parent
            .as_ref()
            .or_else(|| self.children.last())
            .unwrap_or(root)
    }
}

/// Removes the locks and lookup indexes that only a running store keeps, with
/// the same descriptor/depth budget as the staged durability walk.
pub(crate) fn remove_skipped(
    directory: &crate::directory_fs::Directory,
    root_depth: usize,
) -> io::Result<()> {
    directory.walk(root_depth, |in_store, entry| {
        if matches!(entry, crate::directory_fs::WalkEntry::File { .. })
            && classify(in_store) == StoreFile::Skipped
        {
            entry.remove_file()?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spooled_content_requires_a_complete_id() {
        let bytes = [7; 33];
        let mut ids = bytes.as_slice();
        assert_eq!(
            read_spooled_content_id(&mut ids).unwrap(),
            Some(ContentId::from_digest([7; 32]))
        );
        assert_eq!(
            read_spooled_content_id(&mut ids).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(read_spooled_content_id(&mut ids).unwrap(), None);
    }

    #[test]
    fn bounded_cursor_keeps_only_prefix_and_current_parent_and_reuses_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let root = Directory::open(temp.path()).unwrap();
        let a = Path::new("shared/branch/a/file");
        let b = Path::new("shared/branch/b/file");
        let mut writer = PayloadParents::new(&root, 0);
        for path in [a, b] {
            let (parent, leaf) = writer.enter(path, true).unwrap();
            parent.create_file(leaf).unwrap();
        }
        drop(writer);

        let mut reader = PayloadParents::new(&root, 0).with_prefix_limit(1);
        let (parent, leaf) = reader.enter(a, false).unwrap();
        parent.read_file(leaf).unwrap();
        assert_eq!(reader.children.len(), 1);
        assert!(reader.deep_parent.is_some());
        assert!(reader.enter(b, false).unwrap().0.has_file(leaf).unwrap());

        // Disturb the nominal pathname of the current parent while leaving its
        // held directory intact. A sibling lookup must not walk ancestors again.
        let branch = root
            .child(OsStr::new("shared"))
            .unwrap()
            .child(OsStr::new("branch"))
            .unwrap();
        branch
            .replace(OsStr::new("b"), OsStr::new("moved"))
            .unwrap();
        let (parent, sibling) = reader
            .enter(Path::new("shared/branch/b/other"), false)
            .unwrap();
        assert_eq!(sibling, OsStr::new("other"));
        assert!(parent.has_file(leaf).unwrap());
        assert!(reader.enter(a, false).unwrap().0.has_file(leaf).unwrap());
    }
}
