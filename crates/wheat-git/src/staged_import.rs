//! Resumable import into immutable storage. This module deliberately does not publish a repository head.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
};

use gix::bstr::ByteSlice;
use thiserror::Error;
use uuid::Uuid;
use wheat_core::{
    ApplicationResultRecord, AppliedEditEvidence, ByteRange, ChangeId, ChangeProposal,
    DirectoryChunkId, DirectoryEntry, ObjectId, SourceProvenance, Tree, TreeId,
    edit_application::{ApplicationLimits, ApplicationOutcome, apply_edits},
    encode_git_import_source,
};
use wheat_store::{
    ApplicationMapStore, ChunkWalk, CommitContentSource, CommitWriterError, ConflictSetStore,
    ContentMapStore, ContentStore, ContentStoreError, ImmutableObjectStore, MerkleTreeError,
    MerkleTreeStore, PersistedCommitWriter, PrivateStageCommitContent, RepositoryReader,
    RevisionMapStore, StoredDirectory, TreePathShape,
};

use crate::{
    journal::{ImportJournal, JournalDiscovery, JournalError, LfsPolicy, NativeResult},
    lfs::{BlobResolver, BlobResolverError, MissingLfsObject},
    metadata,
};

mod atomic;
mod cache;
mod finalize;
mod rollover;
mod seed;
pub use atomic::{
    AtomicImportError, AtomicImportEvent, AtomicImportPhase, atomic_import,
    atomic_import_with_observer,
};
pub use finalize::{
    FinalizeImportError, FinalizePhase, finalize_import, finalize_import_with_observer,
    finalize_into_network, finalize_into_network_with_observer,
};
pub use rollover::{StageRolloverResult, stage_import_rollover};
pub use seed::{SeedSummary, open_journal};
pub(crate) mod tree_diff;

// These limits keep cache memory per invocation bounded while accommodating the
// shared collection nodes seen during staged-import resume.
const CACHE_ENTRIES: usize = 16_384;
const CACHE_BYTES: usize = 64 * 1024 * 1024;
const PROOF_RECEIPTS: usize = 65_536;

const NAMESPACE: Uuid = Uuid::from_u128(0xc245_a89b_519f_5a4b_9b36_d62b_78f5_2901);
const DISCOVERY_BATCH: usize = 256;
/// The most refs an import pins unless its [`StageImportLimits`] say otherwise.
pub const DEFAULT_MAX_STAGE_REFS: usize = 1024;
/// The most missing Git LFS objects one [`StagedImportError::MissingLfsObjects`] lists
/// unless its [`StageImportLimits`] say otherwise.
pub const DEFAULT_MAX_MISSING_LFS_REPORTS: usize = 256;
/// The bound on a file side the import holds in memory: one captured as guarded text
/// or compared whole. Sides past `tree_diff::STREAMED_BLOB_BYTES` (and every Git LFS
/// object) stream into the store instead, chunked past the chunking threshold, and are
/// bounded only by
/// [`StageImportLimits::max_file_bytes`]; replaying their exact-file edits confirms
/// their content by its manifest without reading it, so this is no ceiling on the
/// files an import takes.
const MAX_IMPORT_FILE_BYTES: usize = 64 * 1024 * 1024;
/// Above this line count, imports retain text as an exact file replacement
/// rather than spending guarded-authoring work proportional to a generated or
/// lock file's size. Ordinary source files remain guarded.
const MAX_IMPORT_GUARDED_LINES: usize = 10_000;

/// The change a Git commit is imported as: the same in every store.
pub(crate) fn import_change_id(commit: &[u8]) -> ChangeId {
    ChangeId::from_import_identity(NAMESPACE, commit)
}

/// Git commit `commit` as a new change depending on `previous` (its first parent's
/// change), exactly as the importer writes it: its edits against the first parent, and
/// its metadata with the commit as provenance. Its content is stored on the way.
pub(crate) fn commit_proposal(
    git: &gix::Repository,
    commit: gix::ObjectId,
    previous: ChangeId,
    content: &ContentStore,
) -> Result<ChangeProposal, StagedImportError> {
    let object = git.find_commit(commit).map_err(git_error_local)?;
    let tree_diff::TreeEdits::Edits(edits) = tree_diff::tree_edits(
        git,
        &object,
        commit.as_bytes(),
        CommitContentSource::checked(content),
        None,
        &tree_diff::ImportSettings::default(),
        None,
    )?
    else {
        unreachable!("only a seeded journal's settings ask for parent values")
    };
    let parents = object
        .parent_ids()
        .map(|parent| parent.detach())
        .collect::<Vec<_>>();
    let (metadata, revision_metadata) =
        metadata(&object, commit.as_bytes(), &parents).map_err(convert_import_error)?;
    Ok(ChangeProposal {
        id: import_change_id(commit.as_bytes()),
        metadata,
        dependencies: [previous].into(),
        revision_metadata,
        edits,
    })
}

pub(crate) fn import_application_limits() -> ApplicationLimits {
    ApplicationLimits {
        // Exact replacement replay may authenticate the target plus both old and
        // new identities in one path group. Duplicate IDs are resolved only once.
        max_resolved_bytes: MAX_IMPORT_FILE_BYTES.saturating_mul(3),
        ..ApplicationLimits::default()
    }
}

/// Default number of commits staged by one [`stage_import`] invocation when
/// `max_commits` is `None`. Callers resume with another invocation; discovery
/// is durably journaled and is likewise bounded to one batch per invocation.
pub const DEFAULT_STAGE_COMMITS: usize = 256;

/// A staged import's policy limits. `Default` is Wheat's own: what the importer did
/// before callers could set them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StageImportLimits {
    /// The most refs (local branches, tags and remote-tracking branches) an import
    /// pins; more fail it with [`StagedImportError::TooManyRefs`].
    pub max_refs: usize,
    /// The longest file an import stores: a Git blob, or the Git LFS object a pointer
    /// names. A longer one fails it with [`StagedImportError::FileTooLarge`]. Files
    /// past the chunking threshold stream, so this is a policy bound, not memory's.
    pub max_file_bytes: u64,
    /// The most missing Git LFS objects one [`StagedImportError::MissingLfsObjects`]
    /// lists; its `total` counts them all.
    pub max_missing_lfs_reports: usize,
}

impl Default for StageImportLimits {
    fn default() -> Self {
        Self {
            max_refs: DEFAULT_MAX_STAGE_REFS,
            max_file_bytes: wheat_core::MAX_CHUNKED_CONTENT_BYTES,
            max_missing_lfs_reports: DEFAULT_MAX_MISSING_LFS_REPORTS,
        }
    }
}

/// How a staged import runs. `Default` keeps every Git LFS pointer as the file it is
/// in Git, within [`StageImportLimits::default`].
///
/// A journal is bound to the LFS policy these options give on first use (see
/// [`LfsPolicy`]): resuming or finalizing it with another is refused.
#[derive(Clone, Copy, Default)]
pub struct StageImportOptions<'a> {
    pub limits: StageImportLimits,
    /// Expands Git LFS pointers in regular and executable files into the objects they
    /// name; `None` keeps them as they are.
    pub blob_resolver: Option<&'a dyn BlobResolver>,
    /// With a resolver, keep a pointer whose object is missing (or cannot be expanded)
    /// as it is, rather than failing the import with
    /// [`StagedImportError::MissingLfsObjects`].
    pub allow_missing_lfs_pointers: bool,
}

impl StageImportOptions<'_> {
    /// The LFS policy these options stage with.
    #[must_use]
    pub fn lfs_policy(&self) -> LfsPolicy {
        match self.blob_resolver {
            None => LfsPolicy::Literal,
            Some(_) => LfsPolicy::Expand {
                allow_missing: self.allow_missing_lfs_pointers,
            },
        }
    }
}

impl std::fmt::Debug for StageImportOptions<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StageImportOptions")
            .field("limits", &self.limits)
            .field("blob_resolver", &self.blob_resolver.map(|_| ".."))
            .field(
                "allow_missing_lfs_pointers",
                &self.allow_missing_lfs_pointers,
            )
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagedBranch {
    /// Full pinned Git ref name (for example `refs/heads/main`).
    pub name: String,
    pub source_oid: Vec<u8>,
    pub native: Option<NativeResult>,
}

/// Progress in immutable staging only. No repository or branch head was published.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagedImportResult {
    /// True only when the durable discovery frontier is exhausted and no work remains.
    pub complete: bool,
    pub completed_commits: usize,
    pub pending_commits: usize,
    /// True when parent discovery remains. Call `stage_import` again before finalizing.
    pub discovery_pending: bool,
    pub branches: BTreeMap<String, StagedBranch>,
}

#[derive(Debug, Error)]
pub enum StagedImportError {
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error("Git import failed: {0}")]
    Git(String),
    #[error(transparent)]
    GitSourceIo(#[from] crate::GitSourceIo),
    #[error(transparent)]
    Content(#[from] ContentStoreError),
    #[error("edit capture failed for Git commit {commit} at {path}: {source}")]
    EditCapture {
        commit: String,
        path: String,
        #[source]
        source: wheat_core::edit_capture::EditCaptureError,
    },
    #[error(transparent)]
    Writer(#[from] CommitWriterError),
    #[error(transparent)]
    Object(#[from] wheat_store::ObjectStoreError),
    #[error("stored native mapping for Git commit {0} is invalid: {1}")]
    InvalidMapping(String, String),
    #[error("Git metadata is not valid UTF-8: {0}")]
    InvalidUtf8(&'static str),
    #[error("Git import exceeded ref limit of {limit}")]
    TooManyRefs { limit: usize },
    #[error("{path} in Git commit {commit} is {length} bytes, past the import's limit of {limit}")]
    FileTooLarge {
        commit: gix::ObjectId,
        path: String,
        length: u64,
        limit: u64,
    },
    /// Pointers whose objects could not be expanded, met staging one commit. Nothing
    /// of that commit was written.
    #[error(
        "{total} Git LFS object(s) could not be expanded, among them: {}",
        list_missing(.missing)
    )]
    MissingLfsObjects {
        /// At most [`StageImportLimits::max_missing_lfs_reports`] of them.
        missing: Vec<MissingLfsObject>,
        total: usize,
    },
    #[error("Git LFS resolver failed for {oid} at {path} in Git commit {commit}: {source}")]
    LfsResolver {
        oid: String,
        path: String,
        commit: gix::ObjectId,
        #[source]
        source: BlobResolverError,
    },
    #[error(
        "Git LFS object {oid} at {path} in Git commit {commit} is not what its pointer names: {source}"
    )]
    LfsObjectInvalid {
        oid: String,
        path: String,
        commit: gix::ObjectId,
        #[source]
        source: Box<ContentStoreError>,
    },
    /// Seeded mappings whose first parent was not seeded: seed it before staging.
    #[error("{unfinished} seeded commit(s) wait for their first parent to be seeded")]
    UnfinishedSeed { unfinished: usize },
}

fn list_missing(missing: &[MissingLfsObject]) -> String {
    missing
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Discover and stage at most `max_commits` additional commits, capped at
/// [`DEFAULT_STAGE_COMMITS`]. `None` uses that bound. Each invocation discovers at
/// most one durable parent frontier of 256 commits; `complete` remains false until
/// that frontier is exhausted. Reopening with changed refs, HEAD, repository path, or
/// format is rejected.
///
/// `options` sets the import's limits and how it treats Git LFS pointers; the
/// journal is bound to its LFS policy on first use.
pub async fn stage_import<O: ImmutableObjectStore>(
    git_path: impl AsRef<Path>,
    journal_path: impl AsRef<Path>,
    objects: &O,
    content: &ContentStore,
    max_commits: Option<usize>,
    options: &StageImportOptions<'_>,
) -> Result<StagedImportResult, StagedImportError> {
    stage_import_inner(
        git_path.as_ref(),
        journal_path.as_ref(),
        objects,
        CommitContentSource::checked(content),
        max_commits,
        options,
        true,
    )
    .await
}

pub(crate) async fn stage_import_deferred(
    git_path: &Path,
    journal_path: &Path,
    target: &PrivateStageCommitContent<'_>,
    max_commits: Option<usize>,
    options: &StageImportOptions<'_>,
) -> Result<StagedImportResult, StagedImportError> {
    stage_import_inner(
        git_path,
        journal_path,
        target.objects(),
        target.source(),
        max_commits,
        options,
        false,
    )
    .await
}

#[tracing::instrument(level = "debug", skip_all)]
async fn stage_import_inner<O: ImmutableObjectStore>(
    git_path: &Path,
    journal_path: &Path,
    objects: &O,
    source: CommitContentSource<'_>,
    max_commits: Option<usize>,
    options: &StageImportOptions<'_>,
    durable_journal: bool,
) -> Result<StagedImportResult, StagedImportError> {
    let open_span = tracing::debug_span!("stage_open").entered();
    let git = gix::open(git_path).map_err(git_error_local)?;
    let branches = pinned_refs(&git, options.limits.max_refs)?;
    let snapshot = snapshot_bytes(&git, git_path, &branches)?;
    let mut journal = if durable_journal {
        ImportJournal::open(journal_path, &snapshot)?
    } else {
        ImportJournal::open_deferred(journal_path, &snapshot)?
    };
    journal.bind_lfs_policy(options.lfs_policy())?;
    let unfinished = journal.unfinished_seeds()?;
    if unfinished != 0 {
        return Err(StagedImportError::UnfinishedSeed { unfinished });
    }
    let settings = tree_diff::ImportSettings::staging(options, journal.is_seeded()?);
    drop(open_span);

    let discovery_pending = discover(&git, &mut journal, &branches)?;

    // Writes deliberately go directly to the buffered backing store: a cache hit
    // must never substitute for storing an object. Durable staging flushes to
    // disk; private staging only flushes to its deferred store. Reads use
    // one invocation-local cache shared by all verifiers and Merkle traversals.
    let batch = wheat_store::BatchObjectStore::new(objects, 1024, 8 * 1024 * 1024);
    let content = source.store();
    let writer =
        PersistedCommitWriter::with_content_source(&batch, source, import_application_limits());
    let empty = writer.empty_view().await?;
    batch.flush().await.map_err(CommitWriterError::from)?;
    let cached = cache::CachedObjects::new(objects, CACHE_ENTRIES, CACHE_BYTES);
    let mut receipts = ProofReceipts::new(PROOF_RECEIPTS);
    let mut verified_completed = HashSet::new();
    let mut proof_work = ProofWork::default();

    // A crash after recording preparation but before promotion leaves mappings that
    // are hints only. Reauthenticate their completed frontier and then the prepared
    // group strictly against the backing store. Cold completed history is verified
    // once at final publication rather than quadratically on every bounded resume.
    let prepared = journal.prepared(DEFAULT_STAGE_COMMITS + 1)?;
    if !prepared.is_empty() {
        let mut valid = prepared.len() <= DEFAULT_STAGE_COMMITS;
        for (oid, native) in &prepared {
            if !valid {
                break;
            }
            if authenticate_completed_parents(
                &cached,
                source,
                &journal,
                empty,
                oid,
                &mut receipts,
                &mut verified_completed,
                &mut proof_work,
            )
            .await
            .is_err()
                || verify_mapping(
                    &cached,
                    source,
                    &journal,
                    empty,
                    oid,
                    *native,
                    &mut receipts,
                    true,
                    &mut proof_work,
                )
                .await
                .is_err()
            {
                valid = false;
                break;
            }
        }
        if valid {
            journal.complete_many(&prepared)?;
        } else {
            journal.reset_prepared()?;
            receipts = ProofReceipts::new(PROOF_RECEIPTS);
            verified_completed.clear();
        }
    }

    let budget = max_commits
        .unwrap_or(DEFAULT_STAGE_COMMITS)
        .min(DEFAULT_STAGE_COMMITS);
    let mut written = 0usize;
    let mut prepared = Vec::with_capacity(budget.min(DEFAULT_STAGE_COMMITS));
    // A commit whose trees cannot be compared (a missing Git LFS object, a file past
    // the limits) fails the invocation, but only after the commits before it are
    // kept: retrying should not stream their LFS objects again.
    let mut failure = None;
    if budget != 0 {
        journal.begin_preparing()?;
    }
    while written < budget {
        let Some(work) = journal.ready(1)?.into_iter().next() else {
            break;
        };
        authenticate_completed_parents(
            &cached,
            source,
            &journal,
            empty,
            &work.oid,
            &mut receipts,
            &mut verified_completed,
            &mut proof_work,
        )
        .await?;
        let oid = gix::ObjectId::from_bytes_or_panic(&work.oid);
        let commit = git.find_commit(oid).map_err(git_error_local)?;
        let parent_native = work
            .parents
            .first()
            .map(|p| journal.mapping(p))
            .transpose()?
            .flatten();
        let parent_view = parent_native.map_or(empty, |p| p.view_id);
        let edits = match commit_edits(
            &git,
            &commit,
            &work.oid,
            &cached,
            source,
            &journal,
            &settings,
            parent_view,
        )
        .await
        {
            Ok(edits) => edits,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        let parents = commit.parent_ids().map(|p| p.detach()).collect::<Vec<_>>();
        let (change_metadata, revision_metadata) =
            metadata(&commit, &work.oid, &parents).map_err(convert_import_error)?;
        let change_id = import_change_id(&work.oid);
        let dependencies = parent_native.map(|p| p.change_id).into_iter().collect();
        let persisted = writer
            .write(
                parent_view,
                ChangeProposal {
                    id: change_id,
                    metadata: change_metadata,
                    dependencies,
                    revision_metadata,
                    edits,
                },
            )
            .await?;
        let native = NativeResult {
            change_id,
            revision_id: persisted.revision_id,
            view_id: persisted.resulting_view,
            application_id: persisted.application_id,
        };
        journal.prepare(&work.oid, native)?;
        prepared.push((work.oid, native));
        written += 1;
    }
    if budget != 0 {
        journal.commit_preparing()?;
    }
    if !prepared.is_empty() {
        // Buffered reads are not proof of durability. One bounded flush covers the
        // staged group. Verify the top-level records in the backing store before
        // journal promotion. The private journal remains provisional along with
        // its backing store. Finalization performs exhaustive authentication.
        batch.flush().await.map_err(CommitWriterError::from)?;
        for (oid, native) in &prepared {
            verify_flushed_mapping(&cached, content, oid, *native).await?;
        }
        journal.complete_many(&prepared)?;
    }
    if let Some(error) = failure {
        return Err(error);
    }
    let (completed_commits, pending_commits) = journal.progress()?;
    let complete = !discovery_pending && pending_commits == 0;
    let mut output = BTreeMap::new();
    for (name, oid) in branches {
        let source_oid = oid.as_bytes().to_vec();
        output.insert(
            name.clone(),
            StagedBranch {
                name,
                native: journal.result(&source_oid)?,
                source_oid,
            },
        );
    }
    journal.close()?;
    Ok(StagedImportResult {
        complete,
        completed_commits,
        pending_commits,
        discovery_pending,
        branches: output,
    })
}

/// The edits `commit` records against its first parent, whose view is `parent_view`.
/// A seeded journal may ask for before-side values from that view first; they are
/// looked up in one shared walk of its tree and the comparison runs again.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(level = "debug", skip_all)]
async fn commit_edits<O: ImmutableObjectStore>(
    git: &gix::Repository,
    commit: &gix::Commit<'_>,
    oid: &[u8],
    objects: &O,
    source: CommitContentSource<'_>,
    journal: &ImportJournal,
    settings: &tree_diff::ImportSettings<'_>,
    parent_view: wheat_core::ViewId,
) -> Result<wheat_core::RevisionEdits, StagedImportError> {
    let paths =
        match tree_diff::tree_edits(git, commit, oid, source, Some(journal), settings, None)? {
            tree_diff::TreeEdits::Edits(edits) => return Ok(edits),
            tree_diff::TreeEdits::NeedsParentValues(paths) => paths,
        };
    let bad = |why: String| StagedImportError::InvalidMapping(hex(oid), why);
    let view = RepositoryReader::new(objects, source.store())
        .view(parent_view)
        .await
        .map_err(|error| bad(error.to_string()))?;
    let lookups = paths.iter().map(String::as_str).collect::<Vec<_>>();
    let values = MerkleTreeStore::new(objects)
        .lookup_many(view.tree, &lookups)
        .await
        .map_err(|error| bad(error.to_string()))?;
    let values = paths.into_iter().zip(values).collect();
    match tree_diff::tree_edits(
        git,
        commit,
        oid,
        source,
        Some(journal),
        settings,
        Some(&values),
    )? {
        tree_diff::TreeEdits::Edits(edits) => Ok(edits),
        tree_diff::TreeEdits::NeedsParentValues(_) => {
            unreachable!("every value asked for was given")
        }
    }
}

/// A step of [`authenticate_tree_once`]: open a directory, or record its receipt and
/// those of the chunks it read once everything below it has authenticated.
enum TreeStep {
    Open(TreeId),
    Close(TreeId, Vec<(DirectoryChunkId, ChunkReceipt)>),
}

/// A wide directory's chunk, authenticated with the chunks below it: its entries are
/// filed under `key_above`, and it holds `entries` of them.
struct ChunkReceipt {
    key_above: Vec<u8>,
    entries: u64,
}

async fn authenticate_tree_once<O: ImmutableObjectStore>(
    trees: &MerkleTreeStore<'_, O>,
    root: TreeId,
    receipts: &mut ProofReceipts,
    pending: &mut Vec<TreeStep>,
) -> Result<(), CommitWriterError> {
    pending.clear();
    pending.push(TreeStep::Open(root));
    while let Some(step) = pending.pop() {
        let tree = match step {
            TreeStep::Open(tree) => tree,
            TreeStep::Close(tree, chunks) => {
                // Record only after every descendant has authenticated successfully.
                for (chunk, receipt) in chunks {
                    receipts.record_chunk(chunk, receipt);
                }
                receipts.record(3, tree.into());
                continue;
            }
        };
        if receipts.contains(3, tree.into()) {
            continue;
        }
        let close = pending.len();
        pending.push(TreeStep::Close(tree, Vec::new()));
        let chunks = match trees.read_stored_directory(tree).await? {
            StoredDirectory::Flat(node) => {
                pending.extend(node.entries.values().filter_map(open_subdirectory));
                Vec::new()
            }
            StoredDirectory::Chunked(header) => {
                authenticate_chunks_once(trees, &header, receipts, pending).await?
            }
        };
        pending[close] = TreeStep::Close(tree, chunks);
    }
    Ok(())
}

fn open_subdirectory(entry: &DirectoryEntry) -> Option<TreeStep> {
    match entry {
        DirectoryEntry::Directory(child) => Some(TreeStep::Open(*child)),
        DirectoryEntry::File(_) => None,
    }
}

/// Reads the chunks of `header` that have no receipt at the key they are reached at,
/// queues the subdirectories they hold, and checks the header's count. Returns the
/// receipts of the chunks read, to record once those subdirectories authenticate.
async fn authenticate_chunks_once<O: ImmutableObjectStore>(
    trees: &MerkleTreeStore<'_, O>,
    header: &wheat_core::ChunkedTree,
    receipts: &ProofReceipts,
    pending: &mut Vec<TreeStep>,
) -> Result<Vec<(DirectoryChunkId, ChunkReceipt)>, CommitWriterError> {
    let mut below = HashMap::new();
    // Each chunk read with its own entries and its children, after its parent.
    let mut read = Vec::new();
    let mut walk = ChunkWalk::new(header);
    while let Some((id, key)) = walk.next_chunk() {
        if let Some(receipt) = receipts.chunk(id)
            && receipt.key_above == key
        {
            below.insert(id, receipt.entries);
            continue;
        }
        let key_above = key.to_vec();
        let chunk = walk.read(trees).await?;
        pending.extend(
            chunk
                .entries
                .iter()
                .filter_map(|entry| open_subdirectory(&entry.entry)),
        );
        read.push((id, key_above, chunk.entries.len() as u64, chunk.children));
    }
    let mut chunks = Vec::with_capacity(read.len());
    for (id, key_above, mut entries, children) in read.into_iter().rev() {
        for child in children {
            entries += below[&child];
        }
        below.insert(id, entries);
        chunks.push((id, ChunkReceipt { key_above, entries }));
    }
    if below[&header.root] != header.count {
        return Err(MerkleTreeError::MalformedDirectory(
            "the entry count does not match the entries",
        )
        .into());
    }
    Ok(chunks)
}

/// Authenticates each content-map node once per invocation, at the key position it
/// is reached at. A view's map shares every subtree its commit did not change with
/// its parent's, so this costs the nodes views differ in, not views × map size.
async fn authenticate_content_map_once<O: ImmutableObjectStore>(
    maps: &ContentMapStore<'_, O>,
    root: wheat_core::ContentMapId,
    receipts: &mut ProofReceipts,
    pending: &mut Vec<(wheat_core::ContentMapId, usize, bool)>,
) -> Result<(), wheat_store::ContentMapError> {
    pending.clear();
    pending.push((root, 0, false));
    while let Some((node_id, position, visited)) = pending.pop() {
        let object_id = node_id.into();
        if receipts.contains_at(1, position, object_id) {
            continue;
        }
        if visited {
            // Record only after every descendant has authenticated successfully.
            receipts.record_at(1, position, object_id);
            continue;
        }
        let node = maps.read_node_at(node_id, position).await?;
        pending.push((node_id, position, true));
        let below = position + node.prefix.len() + 1;
        pending.extend(
            node.children
                .iter()
                .map(|child| (child.child, below, false)),
        );
    }
    Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn verify_flushed_mapping<O: ImmutableObjectStore>(
    objects: &O,
    content: &ContentStore,
    oid: &[u8],
    mapping: NativeResult,
) -> Result<(), StagedImportError> {
    let bad = |why: &str| StagedImportError::InvalidMapping(hex(oid), why.to_owned());
    if mapping.change_id != ChangeId::from_import_identity(NAMESPACE, oid) {
        return Err(bad("change identity"));
    }
    let reader = RepositoryReader::new(objects, content);
    let revision = reader
        .revision(mapping.revision_id)
        .await
        .map_err(|error| bad(&error.to_string()))?;
    let application = reader
        .application(mapping.application_id)
        .await
        .map_err(|error| bad(&error.to_string()))?;
    let view = reader
        .view(mapping.view_id)
        .await
        .map_err(|error| bad(&error.to_string()))?;
    if revision.change_id != mapping.change_id
        || application.revision_id != mapping.revision_id
        || !matches!(
            application.result,
            ApplicationResultRecord::Clean { tree }
                if tree == revision.resulting_tree && tree == view.tree
        )
    {
        return Err(bad("flushed revision/application/view relationship"));
    }
    Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn authenticate_completed_parents<O: ImmutableObjectStore>(
    objects: &O,
    source: CommitContentSource<'_>,
    journal: &ImportJournal,
    empty: wheat_core::ViewId,
    oid: &[u8],
    receipts: &mut ProofReceipts,
    verified: &mut HashSet<Vec<u8>>,
    work: &mut ProofWork,
) -> Result<(), StagedImportError> {
    for parent in journal.parents(oid)? {
        if verified.contains(&parent) {
            continue;
        }
        let Some(native) = journal.result(&parent)? else {
            if journal.mapping(&parent)?.is_some() {
                continue;
            }
            return Err(StagedImportError::InvalidMapping(
                hex(&parent),
                "missing completed or prepared parent".into(),
            ));
        };
        verify_mapping(
            objects, source, journal, empty, &parent, native, receipts, false, work,
        )
        .await?;
        verified.insert(parent);
    }
    Ok(())
}

/// Adds the tips and at most one durable batch of their missing ancestors to the
/// journal, in one transaction; returns whether ancestors remain undiscovered.
/// Repeating invocations eventually reach every ancestor without retaining the source
/// graph in process memory. Fetching the next missing page after each insertion makes
/// a linear history advance by a full batch, rather than just one parent per
/// invocation.
#[tracing::instrument(level = "debug", skip_all)]
fn discover(
    git: &gix::Repository,
    journal: &mut ImportJournal,
    branches: &BTreeMap<String, gix::ObjectId>,
) -> Result<bool, StagedImportError> {
    let discovery = journal.begin_discovery()?;
    let mut parents = Vec::new();
    for oid in branches.values() {
        add_commit(git, &discovery, *oid, &mut parents)?;
    }
    let mut discovered = 0usize;
    while discovered < DISCOVERY_BATCH {
        let missing = discovery.missing_parents(DISCOVERY_BATCH - discovered)?;
        if missing.is_empty() {
            break;
        }
        discovered += missing.len();
        for bytes in missing {
            let oid = gix::ObjectId::from_bytes_or_panic(&bytes);
            add_commit(git, &discovery, oid, &mut parents)?;
        }
    }
    let pending = !discovery.missing_parents(1)?.is_empty();
    discovery.commit()?;
    Ok(pending)
}

/// Adds Git commit `oid` as pending work; `parents` is reused scratch.
fn add_commit(
    git: &gix::Repository,
    discovery: &JournalDiscovery<'_>,
    oid: gix::ObjectId,
    parents: &mut Vec<Vec<u8>>,
) -> Result<(), StagedImportError> {
    let commit = git.find_commit(oid).map_err(git_error_local)?;
    parents.clear();
    parents.extend(commit.parent_ids().map(|p| p.as_bytes().to_vec()));
    discovery.add_pending(oid.as_bytes(), parents)?;
    Ok(())
}

/// Collect all importable refs: local branches, tags, and remote-tracking
/// branches. Each ref is peeled to its target commit OID. Annotated tags
/// (tag objects) are peeled through to the underlying commit; tags that
/// point at non-commit objects (trees, blobs) are silently skipped.
pub(super) fn pinned_refs(
    git: &gix::Repository,
    max_refs: usize,
) -> Result<BTreeMap<String, gix::ObjectId>, StagedImportError> {
    let mut out = BTreeMap::new();
    let platform = git.references().map_err(git_error_local)?;

    // Helper: add refs from one iterator, peeling each to a commit.
    let mut add_refs = |iter: gix::reference::iter::Iter<'_, '_>| -> Result<(), StagedImportError> {
        for reference in iter {
            if out.len() >= max_refs {
                return Err(StagedImportError::TooManyRefs { limit: max_refs });
            }
            let mut reference = reference.map_err(|error| git_error_ref(error.as_ref()))?;
            let name = reference
                .name()
                .as_bstr()
                .to_str()
                .map_err(|_| StagedImportError::InvalidUtf8("ref name"))?
                .to_owned();
            // Peel the reference (follows symrefs) to get the target OID.
            let oid = reference.peel_to_id().map_err(git_error_local)?.detach();
            // For annotated tags the OID points at a tag object, not a
            // commit. Try to peel through to the commit; skip if the
            // target is a non-commit (e.g. a tag pointing at a tree).
            if let Some(commit_oid) = crate::ref_commit(git, oid).map_err(git_error_local)? {
                out.insert(name, commit_oid);
            }
        }
        Ok(())
    };

    add_refs(platform.local_branches().map_err(git_error_local)?)?;
    // Re-acquire the platform for each iterator (gix consumes it).
    let platform = git.references().map_err(git_error_local)?;
    add_refs(platform.tags().map_err(git_error_local)?)?;
    let platform = git.references().map_err(git_error_local)?;
    add_refs(platform.remote_branches().map_err(git_error_local)?)?;

    Ok(out)
}

pub(super) fn snapshot_bytes(
    git: &gix::Repository,
    supplied: &Path,
    branches: &BTreeMap<String, gix::ObjectId>,
) -> Result<Vec<u8>, StagedImportError> {
    let canonical = std::fs::canonicalize(supplied).map_err(|error| {
        crate::GitSourceIo::new(
            format!("canonicalize Git source {}", supplied.display()),
            error,
        )
    })?;
    let head = std::fs::read(git.path().join("HEAD")).map_err(|error| {
        crate::GitSourceIo::new(format!("read Git HEAD in {}", git.path().display()), error)
    })?;
    encode_git_import_source(
        canonical.to_string_lossy().as_bytes(),
        &head,
        branches
            .iter()
            .map(|(name, oid)| (name.as_bytes(), oid.as_bytes())),
    )
    .map_err(|e| StagedImportError::Git(format!("Git source does not encode: {e}")))
}

/// Complete successful set traversals are proof-local receipts. They live only
/// for one `stage_import` call and therefore cannot hide corruption encountered
/// by a later invocation.
struct ProofReceipts {
    max: usize,
    /// Kind, key position (radix nodes are validated relative to it; 0 for
    /// everything else), and object.
    successful: HashSet<(u8, usize, ObjectId)>,
    /// Wide directories' chunks.
    chunks: HashMap<DirectoryChunkId, ChunkReceipt>,
}

impl ProofReceipts {
    fn new(max: usize) -> Self {
        Self {
            max,
            successful: HashSet::new(),
            chunks: HashMap::new(),
        }
    }

    fn chunk(&self, id: DirectoryChunkId) -> Option<&ChunkReceipt> {
        self.chunks.get(&id)
    }

    fn record_chunk(&mut self, id: DirectoryChunkId, receipt: ChunkReceipt) {
        if self.successful.len() + self.chunks.len() < self.max {
            self.chunks.insert(id, receipt);
        }
    }

    fn contains(&self, kind: u8, root: ObjectId) -> bool {
        self.contains_at(kind, 0, root)
    }

    fn record(&mut self, kind: u8, root: ObjectId) {
        self.record_at(kind, 0, root);
    }

    fn contains_at(&self, kind: u8, position: usize, id: ObjectId) -> bool {
        self.successful.contains(&(kind, position, id))
    }

    fn record_at(&mut self, kind: u8, position: usize, id: ObjectId) {
        // Bounded proof memoization is an optimization only; when full, repeat
        // verification rather than retaining unbounded state.
        if self.successful.len() + self.chunks.len() < self.max {
            self.successful.insert((kind, position, id));
        }
    }
}

/// Reusable traversal stacks for one invocation's proofs.
#[derive(Default)]
struct ProofWork {
    trees: Vec<TreeStep>,
    /// Content-map nodes with the key position each is reached at.
    content_maps: Vec<(wheat_core::ContentMapId, usize, bool)>,
}

async fn verify_mapping<O: ImmutableObjectStore>(
    objects: &O,
    source: CommitContentSource<'_>,
    journal: &ImportJournal,
    empty: wheat_core::ViewId,
    oid: &[u8],
    n: NativeResult,
    receipts: &mut ProofReceipts,
    allow_prepared_parent: bool,
    work: &mut ProofWork,
) -> Result<(), StagedImportError> {
    let bad = |why: &str| StagedImportError::InvalidMapping(hex(oid), why.to_owned());
    let parents = journal.parents(oid)?;
    let parent_native = parents
        .first()
        .map(|p| {
            if allow_prepared_parent {
                journal.mapping(p)
            } else {
                journal.result(p)
            }
        })
        .transpose()?
        .flatten();
    if !parents.is_empty() && parent_native.is_none() {
        return Err(bad("missing completed first parent"));
    }
    let expected_target = parent_native.map_or(empty, |p| p.view_id);
    verify_mapping_objects(
        objects,
        source,
        oid,
        n,
        &parents,
        Some(expected_target),
        true,
        receipts,
        work,
    )
    .await?;
    Ok(())
}

/// Authenticates the objects of the mapping `n` of Git commit `oid`, whose ordered Git
/// parents are `parents`: its identity and provenance, its revision, application and
/// view, and when `deep`, every tree and content node it names and its edits replayed
/// against the view its application builds on. That view must be `expected_target`
/// when given; without one (a seeded mapping whose parent is not known yet) it is
/// returned for the caller to check once it is.
#[allow(clippy::too_many_arguments)]
async fn verify_mapping_objects<O: ImmutableObjectStore>(
    objects: &O,
    source: CommitContentSource<'_>,
    oid: &[u8],
    n: NativeResult,
    parents: &[Vec<u8>],
    expected_target: Option<wheat_core::ViewId>,
    deep: bool,
    receipts: &mut ProofReceipts,
    work: &mut ProofWork,
) -> Result<wheat_core::ViewId, StagedImportError> {
    let bad = |why: &str| StagedImportError::InvalidMapping(hex(oid), why.to_owned());
    if n.change_id != ChangeId::from_import_identity(NAMESPACE, oid) {
        return Err(bad("change identity"));
    }
    let reader = RepositoryReader::new(objects, source.store());
    let revision = reader
        .revision(n.revision_id)
        .await
        .map_err(|e| bad(&e.to_string()))?;
    let application = reader
        .application(n.application_id)
        .await
        .map_err(|e| bad(&e.to_string()))?;
    let view = reader
        .view(n.view_id)
        .await
        .map_err(|e| bad(&e.to_string()))?;
    let provenance_ok = revision
        .metadata
        .provenance
        .as_ref()
        .is_some_and(|p: &SourceProvenance| p.system == "git-sha1" && p.object_id == oid);
    if revision.change_id != n.change_id
        || !provenance_ok
        || application.revision_id != n.revision_id
    {
        return Err(bad("revision/application relationship or provenance"));
    }
    // A commit depends on its first parent's change, which every store names alike.
    let dependencies = parents
        .first()
        .map(|parent| import_change_id(parent))
        .into_iter()
        .collect::<BTreeSet<_>>();
    if revision.dependencies != dependencies
        || revision
            .metadata
            .provenance
            .as_ref()
            .is_none_or(|p| p.parent_object_ids != parents)
    {
        return Err(bad("dependencies or parent provenance"));
    }
    let expected_target = expected_target.unwrap_or(application.target_view);
    if application.target_view != expected_target || revision.authored_against != expected_target {
        return Err(bad("revision/application target view"));
    }
    let tree = match application.result {
        ApplicationResultRecord::Clean { tree } => tree,
        _ => return Err(bad("conflicted application")),
    };
    if tree != revision.resulting_tree || view.tree != tree {
        return Err(bad("resulting tree"));
    }
    if !deep {
        return Ok(expected_target);
    }
    // Authenticate every tree node, but only once per invocation. Persistent
    // path-copying shares unchanged subtrees across views; postorder receipts make
    // verification proportional to the union of nodes rather than snapshots × tree.
    authenticate_tree_once(
        &MerkleTreeStore::new(objects),
        tree,
        receipts,
        &mut work.trees,
    )
    .await
    .map_err(|error| bad(&error.to_string()))?;
    authenticate_content_map_once(
        &ContentMapStore::new(objects),
        view.required_content,
        receipts,
        &mut work.content_maps,
    )
    .await
    .map_err(|error| bad(&error.to_string()))?;
    authenticate_set_once(
        &ConflictSetStore::new(objects),
        view.unresolved_conflicts,
        receipts,
        2,
    )
    .await
    .map_err(|error| bad(&error.to_string()))?;

    // Neither the journal nor the claimed trees are authoritative. Authenticate every selected
    // definition and replay it against the authenticated parent before accepting this mapping.
    let parent = reader
        .view(expected_target)
        .await
        .map_err(|e| bad(&e.to_string()))?;
    let trees = MerkleTreeStore::new(objects);
    let mut definitions = Vec::with_capacity(revision.edits.len());
    for id in &revision.edits {
        let edit = reader.edit(*id).await.map_err(|e| bad(&e.to_string()))?;
        if edit.id() != *id {
            return Err(bad("edit identity"));
        }
        definitions.push((*id, edit));
    }
    // Both trees are read with one shared walk over the sorted touched paths, which
    // decodes each directory once. A lookup per edit decoded a wide directory again for
    // every edit below it.
    let paths = definitions
        .iter()
        .map(|(_, edit)| edit.path.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut target = Tree::new();
    let before = trees
        .path_shapes(parent.tree, &paths)
        .await
        .map_err(|e| bad(&e.to_string()))?;
    for (path, shape) in paths.iter().zip(before) {
        // A file at an ancestor means this exact touched path is absent, matching the
        // staged writer's file-to-directory transition semantics.
        if let TreePathShape::File(value) = shape {
            target.insert((*path).to_owned(), value);
        }
    }
    let replay = apply_edits(
        &target,
        definitions.iter().cloned(),
        source,
        import_application_limits(),
    )
    .map_err(|_| bad("edit replay"))?;
    let mut evidence = BTreeMap::new();
    for (id, outcome) in &replay.outcomes {
        // `definitions` follows `revision.edits`, a `BTreeSet`, so it is sorted by ID.
        let edit = definitions
            .binary_search_by(|(candidate, _)| candidate.cmp(id))
            .map(|index| &definitions[index].1)
            .expect("replay reports selected edit");
        let ApplicationOutcome::Applied { read, write } = outcome else {
            return Err(bad("replayed edit did not apply cleanly"));
        };
        evidence.insert(
            *id,
            AppliedEditEvidence {
                target: target.get(&edit.path).copied(),
                read: read.clone().map(byte_range),
                write: write.clone().map(byte_range),
            },
        );
    }
    if evidence != application.applied {
        return Err(bad("application evidence differs from replay"));
    }
    let after = trees
        .path_shapes(tree, &paths)
        .await
        .map_err(|e| bad(&e.to_string()))?;
    for (path, shape) in paths.iter().zip(after) {
        // Likewise a touched path below a file in the result is absent: its directory
        // became a file.
        let value = match shape {
            TreePathShape::File(value) => Some(value),
            _ => None,
        };
        if value != replay.tree.get(*path).copied() {
            return Err(bad("resulting tree differs from replay"));
        }
    }
    if RevisionMapStore::new(objects)
        .get(view.revisions, n.change_id)
        .await
        .map_err(|e| bad(&e.to_string()))?
        != Some(n.revision_id)
        || ApplicationMapStore::new(objects)
            .get(view.applications, n.change_id)
            .await
            .map_err(|e| bad(&e.to_string()))?
            != Some(n.application_id)
    {
        return Err(bad("view maps"));
    }
    Ok(expected_target)
}

async fn authenticate_set_once<S, I>(
    store: &S,
    root: I,
    receipts: &mut ProofReceipts,
    kind: u8,
) -> Result<(), wheat_store::CollectionError>
where
    S: SetAuthentication<I>,
    I: Into<ObjectId> + Copy,
{
    let object_root = root.into();
    if receipts.contains(kind, object_root) {
        return Ok(());
    }
    store.authenticate(root).await?;
    // Record only after the cursor reached its successful end; a corrupt shared
    // node therefore fails on its first encounter and earns no receipt.
    receipts.record(kind, object_root);
    Ok(())
}

trait SetAuthentication<I> {
    async fn authenticate(&self, root: I) -> Result<(), wheat_store::CollectionError>;
}

impl<S: ImmutableObjectStore> SetAuthentication<wheat_core::ConflictSetId>
    for ConflictSetStore<'_, S>
{
    async fn authenticate(
        &self,
        root: wheat_core::ConflictSetId,
    ) -> Result<(), wheat_store::CollectionError> {
        let mut cursor = self.cursor(root).await?;
        while cursor.next().await?.is_some() {}
        Ok(())
    }
}

fn byte_range(range: std::ops::Range<usize>) -> ByteRange {
    ByteRange {
        start: range.start as u64,
        end: range.end as u64,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn git_error_local(e: impl std::error::Error + 'static) -> StagedImportError {
    git_error_ref(&e)
}

fn git_error_ref(e: &(dyn std::error::Error + 'static)) -> StagedImportError {
    match crate::GitSourceIo::from_error(e) {
        Some(io) => io.into(),
        None => StagedImportError::Git(e.to_string()),
    }
}
fn convert_import_error(e: crate::ImportError) -> StagedImportError {
    match e {
        crate::ImportError::InvalidUtf8(x) => StagedImportError::InvalidUtf8(x),
        crate::ImportError::GitSourceIo(error) => error.into(),
        other => StagedImportError::Git(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use object_store::memory::InMemory;
    use wheat_core::ContentId;
    use wheat_store::{ObjectKind, ObjectStoreAdapter, ObjectStoreError, StoredObject};

    use super::*;

    // Open the repository first: these faults belong to snapshotting, not to
    // repository discovery (which can also read HEAD).
    #[cfg(unix)]
    #[test]
    fn snapshot_preserves_source_path_canonicalization_error() {
        let root = tempfile::tempdir().unwrap();
        let git = gix::init(root.path()).unwrap();
        let supplied = root.path().join("loop");
        std::os::unix::fs::symlink("loop", &supplied).unwrap();

        let error = snapshot_bytes(&git, &supplied, &BTreeMap::new()).unwrap_err();
        assert!(
            matches!(error, StagedImportError::GitSourceIo(ref io) if io.source.raw_os_error() == Some(libc::ELOOP)),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_preserves_head_read_error() {
        let root = tempfile::tempdir().unwrap();
        let git = gix::init(root.path()).unwrap();
        let head = git.path().join("HEAD");
        std::fs::remove_file(&head).unwrap();
        std::os::unix::fs::symlink("HEAD", &head).unwrap();

        let error = snapshot_bytes(&git, root.path(), &BTreeMap::new()).unwrap_err();
        assert!(
            matches!(error, StagedImportError::GitSourceIo(ref io) if io.source.raw_os_error() == Some(libc::ELOOP)),
            "{error:?}"
        );
    }

    struct CountingStore {
        inner: ObjectStoreAdapter,
        content_map_reads: AtomicUsize,
        directory_reads: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ImmutableObjectStore for CountingStore {
        async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
            let object = self.inner.get(id).await?;
            match object.kind {
                ObjectKind::ContentMapNode => {
                    self.content_map_reads.fetch_add(1, Ordering::Relaxed);
                }
                ObjectKind::Tree | ObjectKind::ChunkedTree | ObjectKind::DirectoryChunkNode => {
                    self.directory_reads.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            Ok(object)
        }

        async fn put_if_absent(&self, id: ObjectId, bytes: &[u8]) -> Result<(), ObjectStoreError> {
            self.inner.put_if_absent(id, bytes).await
        }

        async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
            self.inner.exists_many(ids).await
        }
    }

    fn content(index: u32) -> ContentId {
        ContentId::of(&index.to_le_bytes())
    }

    fn counting(name: &str) -> CountingStore {
        CountingStore {
            inner: ObjectStoreAdapter::new(Arc::new(InMemory::new()), name),
            content_map_reads: AtomicUsize::new(0),
            directory_reads: AtomicUsize::new(0),
        }
    }

    /// A directory of 1,000 files, file `f7` holding `seven`.
    async fn wide(trees: &MerkleTreeStore<'_, CountingStore>, seven: u32) -> TreeId {
        let mut entries: BTreeMap<String, DirectoryEntry> = (0..1_000)
            .map(|index| {
                let file = wheat_core::FileValue {
                    content: content(index),
                    kind: wheat_core::FileKind::Regular,
                };
                (format!("f{index}"), DirectoryEntry::File(file))
            })
            .collect();
        if let Some(DirectoryEntry::File(file)) = entries.get_mut("f7") {
            file.content = content(seven);
        }
        trees
            .write_node(&wheat_core::DirectoryNode { entries })
            .await
            .unwrap()
    }

    /// A second version of a wide directory reads only its header and the chunks
    /// it changed.
    #[tokio::test]
    async fn wide_directory_chunks_are_authenticated_once() {
        let objects = counting("wide-directory");
        let trees = MerkleTreeStore::new(&objects);
        let before = wide(&trees, 7).await;
        let after = wide(&trees, 10_000).await;
        let mut receipts = ProofReceipts::new(PROOF_RECEIPTS);
        let mut pending = Vec::new();

        authenticate_tree_once(&trees, before, &mut receipts, &mut pending)
            .await
            .unwrap();
        objects.directory_reads.store(0, Ordering::Relaxed);
        authenticate_tree_once(&trees, after, &mut receipts, &mut pending)
            .await
            .unwrap();
        let changed = objects.directory_reads.load(Ordering::Relaxed);
        // The header and the chunks on `f7`'s key path.
        assert!(changed <= 4, "{changed} objects read for a one-file change");

        // A header over those chunks with another count is refused.
        let StoredDirectory::Chunked(header) = trees.read_stored_directory(after).await.unwrap()
        else {
            panic!("1,000 files are chunked");
        };
        let miscounted = wheat_core::ChunkedTree::new(header.count + 1, header.root).unwrap();
        objects
            .put_if_absent(miscounted.id().into(), &miscounted.canonical_bytes())
            .await
            .unwrap();
        assert!(
            authenticate_tree_once(&trees, miscounted.id(), &mut receipts, &mut pending)
                .await
                .is_err()
        );
    }

    /// A second map sharing all but one path with an authenticated one reads only that
    /// path's nodes.
    #[tokio::test]
    async fn content_map_nodes_are_authenticated_once() {
        let objects = counting("shared-map");
        let maps = ContentMapStore::new(&objects);
        let base = maps
            .adjust(
                maps.empty_root().await.unwrap(),
                (0..512).map(|index| (content(index), 1)),
            )
            .await
            .unwrap();
        let next = maps.adjust(base, [(content(10_000), 1)]).await.unwrap();
        let mut receipts = ProofReceipts::new(PROOF_RECEIPTS);
        let mut pending = Vec::new();

        objects.content_map_reads.store(0, Ordering::Relaxed);
        authenticate_content_map_once(&maps, base, &mut receipts, &mut pending)
            .await
            .unwrap();
        let whole = objects.content_map_reads.load(Ordering::Relaxed);
        assert!(whole > 100, "{whole} nodes in a 512-blob map");

        objects.content_map_reads.store(0, Ordering::Relaxed);
        authenticate_content_map_once(&maps, next, &mut receipts, &mut pending)
            .await
            .unwrap();
        authenticate_content_map_once(&maps, base, &mut receipts, &mut pending)
            .await
            .unwrap();
        let changed = objects.content_map_reads.load(Ordering::Relaxed);
        // The new root and at most the one child holding the new blob.
        assert!(changed <= 2, "{changed} nodes read for a one-blob change");
    }

    /// A map with an unreadable node fails and earns no receipt, so it fails again.
    #[tokio::test]
    async fn a_failed_content_map_earns_no_receipt() {
        let objects = counting("broken-map");
        let mut nodes = Vec::new();
        let root =
            wheat_core::build_content_map((0..512).map(|index| (content(index), 1)), |node| {
                nodes.push(node)
            });
        // Store every node but one child.
        let root_id = ObjectId::from(root);
        let missing = nodes.iter().find(|node| node.id != root_id).unwrap().id;
        for node in nodes.iter().filter(|node| node.id != missing) {
            objects.put_if_absent(node.id, &node.bytes).await.unwrap();
        }
        let maps = ContentMapStore::new(&objects);
        let mut receipts = ProofReceipts::new(PROOF_RECEIPTS);
        let mut pending = Vec::new();
        for _ in 0..2 {
            assert!(
                authenticate_content_map_once(&maps, root, &mut receipts, &mut pending)
                    .await
                    .is_err()
            );
        }
        assert!(!receipts.contains_at(1, 0, root_id));
    }
}
