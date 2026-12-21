//! Git compatibility boundary for Wheat.
//!
//! The initial importer treats every Git commit as one synthetic Wheat change.
//! Its first parent is the semantic dependency; additional merge parents are
//! retained only as source provenance.

pub mod bridge;
pub mod export;
pub mod journal;
pub mod lfs;
pub mod pull;
pub mod push;
mod staged_import;
pub mod submodule;
pub use staged_import::{
    AtomicImportError, AtomicImportEvent, AtomicImportPhase, DEFAULT_MAX_MISSING_LFS_REPORTS,
    DEFAULT_MAX_STAGE_REFS, DEFAULT_STAGE_COMMITS, FinalizeImportError, FinalizePhase, SeedSummary,
    StageImportLimits, StageImportOptions, StageRolloverResult, StagedBranch, StagedImportError,
    StagedImportResult, atomic_import, atomic_import_with_observer, finalize_import,
    finalize_import_with_observer, finalize_into_network, finalize_into_network_with_observer,
    open_journal, stage_import, stage_import_rollover,
};

/// Derive a wheat label name from a full git ref.
///
/// - `refs/heads/foo` → `"foo"`
/// - `refs/tags/v1.0` → `"tags/v1.0"`
/// - `refs/remotes/origin/main` → `"remotes/origin/main"`
pub fn ref_to_label_name(full_ref: &str) -> &str {
    full_ref
        .strip_prefix("refs/heads/")
        .unwrap_or_else(|| full_ref.strip_prefix("refs/").unwrap_or(full_ref))
}

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Instant,
};

use gix::bstr::ByteSlice;
use thiserror::Error;
use uuid::Uuid;
use wheat_core::{
    Actor, ApplicationContext, ChangeId, ChangeMetadata, ChangeProposal, ContentId, EditTransition,
    FileKind, FileValue, Repository, RevisionEdits, RevisionMetadata, SourceProvenance, Timestamp,
    Tree, VerifiedContent, ViewId,
    edit_capture::{FileSnapshot, capture_edit},
    guarded,
};
use wheat_store::{ContentItem, ContentStore, ContentStoreError};

const GIT_IMPORT_NAMESPACE: Uuid = Uuid::from_u128(0xc245_a89b_519f_5a4b_9b36_d62b_78f5_2901);

/// Resource limits for the direct Git importer.
///
/// The direct importer intentionally materializes a complete [`Repository`], so it
/// rejects source histories that exceed these limits instead of returning a partial
/// repository. `Default` is conservative and is used by [`import_repository`] and
/// [`import_open_repository`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImportLimits {
    /// Maximum local branches examined at the Git boundary.
    pub max_branches: usize,
    /// Maximum distinct commits reachable from local branch tips.
    pub max_reachable_commits: usize,
    /// Maximum entries across all unique, materialized flat Git trees.
    pub max_flat_tree_entries: usize,
    /// Maximum UTF-8 path bytes across all unique, materialized flat Git trees.
    pub max_flat_tree_bytes: usize,
    /// Maximum number of unique content objects held before `put_many`.
    pub max_pending_content_count: usize,
    /// Maximum bytes of unique content held before `put_many`.
    pub max_pending_content_bytes: usize,
}

impl Default for ImportLimits {
    fn default() -> Self {
        Self {
            max_branches: 256,
            max_reachable_commits: 10_000,
            max_flat_tree_entries: 250_000,
            max_flat_tree_bytes: 64 * 1024 * 1024,
            max_pending_content_count: 100_000,
            max_pending_content_bytes: 256 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportLimit {
    Branches,
    ReachableCommits,
    FlatTreeEntries,
    FlatTreeBytes,
    PendingContentCount,
    PendingContentBytes,
}

impl std::fmt::Display for ImportLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Branches => "branches",
            Self::ReachableCommits => "reachable commits",
            Self::FlatTreeEntries => "flat tree entries",
            Self::FlatTreeBytes => "flat tree bytes",
            Self::PendingContentCount => "pending content count",
            Self::PendingContentBytes => "pending content bytes",
        })
    }
}

#[derive(Default)]
struct ImportAccounting {
    flat_tree_entries: usize,
    flat_tree_bytes: usize,
    pending_content_count: usize,
    pending_content_bytes: usize,
}

impl ImportAccounting {
    fn add(
        current: &mut usize,
        limit: ImportLimit,
        amount: usize,
        maximum: usize,
    ) -> Result<(), ImportError> {
        let actual = current
            .checked_add(amount)
            .ok_or(ImportError::LimitExceeded {
                limit,
                actual: usize::MAX,
                maximum,
            })?;
        if actual > maximum {
            return Err(ImportError::LimitExceeded {
                limit,
                actual,
                maximum,
            });
        }
        *current = actual;
        Ok(())
    }

    fn tree_entry(&mut self, path_bytes: usize, limits: ImportLimits) -> Result<(), ImportError> {
        Self::add(
            &mut self.flat_tree_entries,
            ImportLimit::FlatTreeEntries,
            1,
            limits.max_flat_tree_entries,
        )?;
        Self::add(
            &mut self.flat_tree_bytes,
            ImportLimit::FlatTreeBytes,
            path_bytes,
            limits.max_flat_tree_bytes,
        )
    }

    fn content(&mut self, bytes: usize, limits: ImportLimits) -> Result<(), ImportError> {
        Self::add(
            &mut self.pending_content_count,
            ImportLimit::PendingContentCount,
            1,
            limits.max_pending_content_count,
        )?;
        Self::add(
            &mut self.pending_content_bytes,
            ImportLimit::PendingContentBytes,
            bytes,
            limits.max_pending_content_bytes,
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportedCommit {
    pub change_id: ChangeId,
    pub revision_id: wheat_core::RevisionId,
    pub resulting_view: ViewId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportedBranch {
    pub name: String,
    pub tip: ImportedCommit,
}

#[derive(Clone, Debug)]
pub struct ImportResult {
    pub repository: Repository,
    pub branches: BTreeMap<String, ImportedBranch>,
    pub commits: BTreeMap<Vec<u8>, ImportedCommit>,
    pub commit_count: usize,
    pub merge_count: usize,
    pub unique_content: usize,
}

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("Git import failed: {0}")]
    Git(String),
    #[error(transparent)]
    GitSourceIo(#[from] GitSourceIo),
    #[error("content retention failed")]
    Content(#[from] ContentStoreError),
    #[error("edit capture failed: {0}")]
    EditCapture(#[from] wheat_core::edit_capture::EditCaptureError),
    #[error("Wheat import failed: {0}")]
    Wheat(#[from] wheat_core::RepositoryError),
    #[error("Git metadata is not valid UTF-8: {0}")]
    InvalidUtf8(&'static str),
    #[error("Git commit graph contains a cycle")]
    CommitCycle,
    #[error("Git import exceeded {limit}: {actual} > {maximum}")]
    LimitExceeded {
        limit: ImportLimit,
        actual: usize,
        maximum: usize,
    },
}

/// Imports using [`ImportLimits::default`]. Use [`import_repository_with_limits`]
/// when the source is expected to exceed the documented conservative defaults.
pub fn import_repository(
    path: impl AsRef<Path>,
    content: &ContentStore,
) -> Result<ImportResult, ImportError> {
    import_repository_with_limits(path, content, ImportLimits::default())
}

pub fn import_repository_with_limits(
    path: impl AsRef<Path>,
    content: &ContentStore,
    limits: ImportLimits,
) -> Result<ImportResult, ImportError> {
    let git = gix::open(path.as_ref()).map_err(git_error)?;
    import_open_repository_with_limits(&git, content, limits)
}

/// Imports using [`ImportLimits::default`]. Use [`import_open_repository_with_limits`]
/// when the source is expected to exceed the documented conservative defaults.
pub fn import_open_repository(
    git: &gix::Repository,
    content: &ContentStore,
) -> Result<ImportResult, ImportError> {
    import_open_repository_with_limits(git, content, ImportLimits::default())
}

pub fn import_open_repository_with_limits(
    git: &gix::Repository,
    content: &ContentStore,
    limits: ImportLimits,
) -> Result<ImportResult, ImportError> {
    let profile = std::env::var_os("WHEAT_IMPORT_PROFILE").is_some();
    let started = Instant::now();
    let branches = ref_tips(git, limits)?;
    let order = commit_order(git, branches.values().copied(), limits)?;
    if profile {
        eprintln!("graph_ms={:.3}", started.elapsed().as_secs_f64() * 1_000.0);
    }
    let prepare_started = Instant::now();
    let mut repository = Repository::new(Tree::new());
    let mut imported = BTreeMap::<Vec<u8>, ImportedCommit>::new();
    let mut merge_count = 0;
    let mut unique_content = BTreeSet::new();
    let mut tree_cache = BTreeMap::new();
    let mut blob_cache = BTreeMap::new();
    let mut pending_content = BTreeMap::new();
    let mut base_hints: BTreeMap<ContentId, ContentId> = BTreeMap::new();
    let mut accounting = ImportAccounting::default();
    let mut proposals = Vec::with_capacity(order.len());
    let mut commit_changes = BTreeMap::new();

    for oid in order {
        let commit = git.find_commit(oid).map_err(git_error)?;
        let mut parents = Vec::new();
        for parent in commit.parent_ids() {
            if parents.len() >= limits.max_reachable_commits {
                return Err(ImportError::LimitExceeded {
                    limit: ImportLimit::ReachableCommits,
                    actual: parents.len().saturating_add(1),
                    maximum: limits.max_reachable_commits,
                });
            }
            parents.push(parent.detach());
        }
        merge_count += usize::from(parents.len() > 1);
        let tree = materialize_commit_tree(
            git,
            oid,
            &mut unique_content,
            &mut tree_cache,
            &mut blob_cache,
            &mut pending_content,
            &mut accounting,
            limits,
        )?;
        let parent_tree = parents
            .first()
            .map(|parent| {
                materialize_commit_tree(
                    git,
                    *parent,
                    &mut unique_content,
                    &mut tree_cache,
                    &mut blob_cache,
                    &mut pending_content,
                    &mut accounting,
                    limits,
                )
            })
            .transpose()?
            .unwrap_or_default();
        // Collect delta base hints: when a file at path P changes from
        // ContentId A → B, content B can be delta-encoded against A.
        for (path, new_value) in &tree {
            if let Some(old_value) = parent_tree.get(path)
                && old_value.content != new_value.content
            {
                base_hints
                    .entry(new_value.content)
                    .or_insert(old_value.content);
            }
        }
        let edits = edits_between(
            &parent_tree,
            &tree,
            &mut pending_content,
            &mut accounting,
            limits,
        )?;
        let oid_bytes = oid.as_bytes().to_vec();
        let change_id = ChangeId::from_import_identity(GIT_IMPORT_NAMESPACE, &oid_bytes);
        let dependency = parents
            .first()
            .map(|parent| {
                *commit_changes
                    .get(parent.as_bytes())
                    .expect("parents are prepared before children")
            })
            .into_iter();
        let metadata = metadata(&commit, &oid_bytes, &parents)?;
        proposals.push(ChangeProposal {
            id: change_id,
            metadata: metadata.0,
            dependencies: dependency.collect(),
            revision_metadata: metadata.1,
            edits,
        });
        commit_changes.insert(oid_bytes, change_id);
    }

    let pending_content = pending_content
        .iter()
        .map(|(id, content)| ContentItem::new(content.borrowed(), base_hints.get(id).copied()))
        .collect::<Vec<_>>();
    content.put_many_with_bases(&pending_content, 16)?;
    if profile {
        eprintln!(
            "prepare_ms={:.3}",
            prepare_started.elapsed().as_secs_f64() * 1_000.0
        );
    }
    let materialize_started = Instant::now();
    let base = repository.base_view().id;
    let outcomes =
        repository.import_changes(base, base, proposals, ApplicationContext::new(content))?;
    if profile {
        eprintln!(
            "materialize_ms={:.3}",
            materialize_started.elapsed().as_secs_f64() * 1_000.0
        );
    }
    for (oid, change_id) in commit_changes {
        let outcome = &outcomes[&change_id];
        imported.insert(
            oid,
            ImportedCommit {
                change_id,
                revision_id: outcome.revision_id,
                resulting_view: outcome.resulting_view,
            },
        );
    }

    let mut imported_branches = BTreeMap::new();
    for (name, oid) in branches {
        let tip = imported
            .get(oid.as_bytes())
            .expect("branch tip was imported")
            .clone();
        imported_branches.insert(name.clone(), ImportedBranch { name, tip });
    }
    Ok(ImportResult {
        commit_count: imported.len(),
        merge_count,
        unique_content: unique_content.len(),
        repository,
        branches: imported_branches,
        commits: imported,
    })
}

/// Collect all importable ref tips: local branches, tags, and remote-tracking
/// branches. Each ref is peeled to its target commit OID; annotated tags are
/// peeled through to the underlying commit. Non-commit targets are skipped.
fn ref_tips(
    git: &gix::Repository,
    limits: ImportLimits,
) -> Result<BTreeMap<String, gix::ObjectId>, ImportError> {
    let mut out = BTreeMap::new();

    let mut add_refs = |iter: gix::reference::iter::Iter<'_, '_>| -> Result<(), ImportError> {
        for reference in iter {
            let actual = out.len().checked_add(1).ok_or(ImportError::LimitExceeded {
                limit: ImportLimit::Branches,
                actual: usize::MAX,
                maximum: limits.max_branches,
            })?;
            if actual > limits.max_branches {
                return Err(ImportError::LimitExceeded {
                    limit: ImportLimit::Branches,
                    actual,
                    maximum: limits.max_branches,
                });
            }
            let mut reference = reference.map_err(|error| git_error_ref(error.as_ref()))?;
            let name = reference
                .name()
                .as_bstr()
                .to_str()
                .map_err(|_| ImportError::InvalidUtf8("ref name"))?
                .to_owned();
            let oid = reference.peel_to_id().map_err(git_error)?.detach();
            // Peel through annotated tags to the underlying commit.
            if let Some(commit_oid) = ref_commit(git, oid).map_err(git_error)? {
                out.insert(name, commit_oid);
            }
        }
        Ok(())
    };

    let platform = git.references().map_err(git_error)?;
    add_refs(platform.local_branches().map_err(git_error)?)?;
    let platform = git.references().map_err(git_error)?;
    add_refs(platform.tags().map_err(git_error)?)?;
    let platform = git.references().map_err(git_error)?;
    add_refs(platform.remote_branches().map_err(git_error)?)?;

    Ok(out)
}

fn commit_order(
    git: &gix::Repository,
    tips: impl IntoIterator<Item = gix::ObjectId>,
    limits: ImportLimits,
) -> Result<Vec<gix::ObjectId>, ImportError> {
    enum Visit {
        Enter(gix::ObjectId),
        Exit(gix::ObjectId),
    }

    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut order = Vec::new();
    for tip in tips {
        let mut pending = vec![Visit::Enter(tip)];
        while let Some(visit) = pending.pop() {
            match visit {
                Visit::Enter(oid) => {
                    let key = oid.as_bytes().to_vec();
                    if visited.contains(&key) {
                        continue;
                    }
                    if !visiting.insert(key) {
                        return Err(ImportError::CommitCycle);
                    }
                    let discovered = visiting.len().checked_add(visited.len()).ok_or(
                        ImportError::LimitExceeded {
                            limit: ImportLimit::ReachableCommits,
                            actual: usize::MAX,
                            maximum: limits.max_reachable_commits,
                        },
                    )?;
                    if discovered > limits.max_reachable_commits {
                        return Err(ImportError::LimitExceeded {
                            limit: ImportLimit::ReachableCommits,
                            actual: discovered,
                            maximum: limits.max_reachable_commits,
                        });
                    }
                    let commit = git.find_commit(oid).map_err(git_error)?;
                    let mut parents = Vec::new();
                    for parent in commit.parent_ids() {
                        if parents.len() >= limits.max_reachable_commits {
                            return Err(ImportError::LimitExceeded {
                                limit: ImportLimit::ReachableCommits,
                                actual: parents.len().saturating_add(1),
                                maximum: limits.max_reachable_commits,
                            });
                        }
                        parents.push(parent.detach());
                    }
                    // Bound the explicit DFS work stack too: a wide merge graph can
                    // enqueue duplicate parents before they are marked visited.
                    let queued = pending
                        .len()
                        .checked_add(parents.len())
                        .and_then(|count| count.checked_add(1)) // Exit(oid)
                        .ok_or(ImportError::LimitExceeded {
                            limit: ImportLimit::ReachableCommits,
                            actual: usize::MAX,
                            maximum: limits.max_reachable_commits,
                        })?;
                    if queued > limits.max_reachable_commits {
                        return Err(ImportError::LimitExceeded {
                            limit: ImportLimit::ReachableCommits,
                            actual: queued,
                            maximum: limits.max_reachable_commits,
                        });
                    }
                    pending.push(Visit::Exit(oid));
                    pending.extend(parents.into_iter().rev().map(Visit::Enter));
                }
                Visit::Exit(oid) => {
                    let key = oid.as_bytes().to_vec();
                    visiting.remove(&key);
                    if visited.insert(key) {
                        order.push(oid);
                    }
                }
            }
        }
    }
    Ok(order)
}

fn materialize_commit_tree(
    git: &gix::Repository,
    commit: gix::ObjectId,
    unique_content: &mut BTreeSet<ContentId>,
    tree_cache: &mut BTreeMap<Vec<u8>, Tree>,
    blob_cache: &mut BTreeMap<(Vec<u8>, bool), ContentId>,
    pending_content: &mut BTreeMap<ContentId, VerifiedContent>,
    accounting: &mut ImportAccounting,
    limits: ImportLimits,
) -> Result<Tree, ImportError> {
    let tree = git
        .find_commit(commit)
        .map_err(git_error)?
        .tree()
        .map_err(git_error)?;
    let key = tree.id().as_bytes().to_vec();
    if let Some(cached) = tree_cache.get(&key) {
        return Ok(cached.clone());
    }
    flatten_tree(
        &tree,
        unique_content,
        tree_cache,
        blob_cache,
        pending_content,
        accounting,
        limits,
    )
}

fn flatten_tree(
    tree: &gix::Tree<'_>,
    unique_content: &mut BTreeSet<ContentId>,
    tree_cache: &mut BTreeMap<Vec<u8>, Tree>,
    blob_cache: &mut BTreeMap<(Vec<u8>, bool), ContentId>,
    pending_content: &mut BTreeMap<ContentId, VerifiedContent>,
    accounting: &mut ImportAccounting,
    limits: ImportLimits,
) -> Result<Tree, ImportError> {
    let tree_oid = tree.id().as_bytes().to_vec();
    if let Some(cached) = tree_cache.get(&tree_oid) {
        return Ok(cached.clone());
    }

    let mut output = Tree::new();
    for entry in tree.iter() {
        let entry = entry.map_err(git_error)?;
        let name = entry
            .filename()
            .to_str()
            .map_err(|_| ImportError::InvalidUtf8("tree path"))?;
        if entry.mode().is_tree() {
            let child = entry
                .object()
                .map_err(git_error)?
                .try_into_tree()
                .map_err(git_error)?;
            for (path, id) in flatten_tree(
                &child,
                unique_content,
                tree_cache,
                blob_cache,
                pending_content,
                accounting,
                limits,
            )? {
                let path = format!("{name}/{path}");
                accounting.tree_entry(path.len(), limits)?;
                output.insert(path, id);
            }
        } else if entry.mode().is_commit() {
            // A gitlink: record the pinned commit id itself as the entry's content. The
            // submodule's own objects are never read, so an orphan gitlink (no
            // `.gitmodules` entry) imports the same way.
            let oid = entry.id();
            let captured = VerifiedContent::new(Cow::Borrowed(oid.as_bytes()));
            let id = captured.id();
            if let std::collections::btree_map::Entry::Vacant(entry) = pending_content.entry(id) {
                accounting.content(captured.len(), limits)?;
                entry.insert(captured.into_owned());
            }
            unique_content.insert(id);
            accounting.tree_entry(name.len(), limits)?;
            output.insert(
                name.to_owned(),
                FileValue {
                    content: id,
                    kind: FileKind::GitSubmodule,
                },
            );
        } else {
            let mode = entry.mode();
            let kind = if mode.is_link() {
                FileKind::Symlink
            } else if mode.is_executable() {
                FileKind::Executable
            } else {
                FileKind::Regular
            };
            let oid = entry.id().as_bytes().to_vec();
            // A Git blob can appear both as a symlink target (always raw) and as a
            // regular/executable file (canonical text capture), so OID alone is
            // not a sufficient cache key.
            let cache_key = (oid, kind == FileKind::Symlink);
            let id = if let Some(id) = blob_cache.get(&cache_key) {
                *id
            } else {
                let blob = entry
                    .object()
                    .map_err(git_error)?
                    .try_into_blob()
                    .map_err(git_error)?;
                let captured = VerifiedContent::new(capture_blob(&blob.data, kind));
                let id = captured.id();
                if let std::collections::btree_map::Entry::Vacant(entry) = pending_content.entry(id)
                {
                    accounting.content(captured.len(), limits)?;
                    entry.insert(captured.into_owned());
                }
                blob_cache.insert(cache_key, id);
                id
            };
            unique_content.insert(id);
            accounting.tree_entry(name.len(), limits)?;
            output.insert(name.to_owned(), FileValue { content: id, kind });
        }
    }
    tree_cache.insert(tree_oid, output.clone());
    Ok(output)
}

fn capture_blob(bytes: &[u8], kind: FileKind) -> Cow<'_, [u8]> {
    if kind == FileKind::Symlink {
        return Cow::Borrowed(bytes);
    }
    match wheat_core::text_capture::capture(bytes) {
        wheat_core::text_capture::CapturedBytes::Text(Cow::Borrowed(text)) => {
            Cow::Borrowed(text.as_bytes())
        }
        wheat_core::text_capture::CapturedBytes::Text(Cow::Owned(text)) => {
            Cow::Owned(text.into_bytes())
        }
        wheat_core::text_capture::CapturedBytes::Binary(bytes) => bytes,
    }
}

fn edits_between(
    parent: &Tree,
    current: &Tree,
    content: &mut BTreeMap<ContentId, VerifiedContent>,
    accounting: &mut ImportAccounting,
    limits: ImportLimits,
) -> Result<RevisionEdits, ImportError> {
    let paths = parent.keys().chain(current.keys()).collect::<BTreeSet<_>>();
    let mut edits = BTreeMap::new();
    for path in paths {
        let before = parent.get(path).copied();
        let after = current.get(path).copied();
        if before == after {
            continue;
        }
        let before_bytes = before.map(|value| {
            content
                .get(&value.content)
                .expect("materialized Git content is retained before edit capture")
                .bytes()
        });
        let after_bytes = after.map(|value| {
            content
                .get(&value.content)
                .expect("materialized Git content is retained before edit capture")
                .bytes()
        });
        let captured = capture_edit(
            path,
            before.zip(before_bytes).map(|(value, bytes)| FileSnapshot {
                kind: value.kind,
                bytes,
            }),
            after.zip(after_bytes).map(|(value, bytes)| FileSnapshot {
                kind: value.kind,
                bytes,
            }),
            None,
            guarded::Limits::default(),
        )?;
        edits.extend(captured.edits);
        for (id, captured) in captured.content {
            if let std::collections::btree_map::Entry::Vacant(entry) = content.entry(id) {
                // Guarded capture may retain replacement fragments in addition to
                // tree blobs; charge them before copying into the pending map.
                accounting.content(captured.len(), limits)?;
                entry.insert(captured);
            }
        }
    }
    let added = edits.keys().copied().collect();
    Ok(RevisionEdits {
        edits,
        transition: EditTransition {
            added,
            ..EditTransition::default()
        },
    })
}

fn metadata(
    commit: &gix::Commit<'_>,
    oid: &[u8],
    parents: &[gix::ObjectId],
) -> Result<(ChangeMetadata, RevisionMetadata), ImportError> {
    let message = commit.message_raw().map_err(git_error)?;
    let message = message
        .to_str()
        .map_err(|_| ImportError::InvalidUtf8("commit message"))?
        .to_owned();
    let author = commit.author().map_err(git_error)?;
    let committer = commit.committer().map_err(git_error)?;
    let provenance = SourceProvenance {
        system: "git-sha1".into(),
        object_id: oid.to_vec(),
        parent_object_ids: parents
            .iter()
            .map(|parent| parent.as_bytes().to_vec())
            .collect(),
    };
    let title = message.lines().next().unwrap_or_default().to_owned();
    let description = message
        .split_once('\n')
        .map_or_else(String::new, |(_, rest)| rest.trim_start().to_owned());
    let author_actor = actor(author)?;
    let committer_actor = actor(committer)?;
    let authored_at = timestamp(author)?;
    let committed_at = timestamp(committer)?;
    Ok((
        ChangeMetadata {
            title,
            description,
            creator: author_actor.clone(),
            created_at: authored_at,
            provenance: Some(provenance.clone()),
        },
        RevisionMetadata {
            message,
            author: author_actor,
            authored_at,
            committer: committer_actor,
            committed_at,
            provenance: Some(provenance),
        },
    ))
}

fn actor(signature: gix::actor::SignatureRef<'_>) -> Result<Actor, ImportError> {
    Ok(Actor {
        name: signature
            .name
            .to_str()
            .map_err(|_| ImportError::InvalidUtf8("actor name"))?
            .to_owned(),
        email: signature
            .email
            .to_str()
            .map_err(|_| ImportError::InvalidUtf8("actor email"))?
            .to_owned(),
    })
}

fn timestamp(signature: gix::actor::SignatureRef<'_>) -> Result<Timestamp, ImportError> {
    let time = signature.time().map_err(git_error)?;
    Ok(Timestamp {
        seconds: time.seconds,
        offset_minutes: i16::try_from(time.offset / 60)
            .map_err(|_| ImportError::Git("timestamp offset exceeds i16".into()))?,
    })
}

/// An operating-system error while reading the Git import source.
#[derive(Debug, Error)]
#[error("Git source I/O failed: {context}")]
pub struct GitSourceIo {
    context: String,
    #[source]
    pub source: std::io::Error,
}

impl GitSourceIo {
    /// Describe the Git source operation that failed and retain the original I/O cause.
    pub fn new(context: String, source: std::io::Error) -> Self {
        Self { context, source }
    }

    fn from_error(error: &(dyn std::error::Error + 'static)) -> Option<Self> {
        let mut cause = Some(error);
        let mut outer_io = None;
        while let Some(current) = cause {
            // gix::open::Error::Io is transparent, so its source() can skip
            // the io::Error wrapper (and with it, a raw OS error number).
            let io = match current.downcast_ref::<gix::open::Error>() {
                Some(gix::open::Error::Io(io)) => Some(io),
                _ => current.downcast_ref::<std::io::Error>(),
            };
            if let Some(io) = io {
                if io.kind() != std::io::ErrorKind::Other {
                    outer_io = Some(io);
                }
                if let Some(code) = io.raw_os_error() {
                    return Some(Self::new(
                        error.to_string(),
                        std::io::Error::from_raw_os_error(code),
                    ));
                }
                // `io::Error::other` can wrap a typed gitoxide error; look for
                // its underlying OS error before accepting this wrapper.
                cause = io
                    .get_ref()
                    .map(|inner| inner as &(dyn std::error::Error + 'static));
            } else {
                cause = current.source();
            }
        }
        outer_io.map(|io| {
            Self::new(
                error.to_string(),
                std::io::Error::new(io.kind(), io.to_string()),
            )
        })
    }
}

// A non-commit ref or a genuinely missing object can be skipped. An I/O
// failure must never silently remove a branch from the pinned snapshot.
fn ref_commit(
    git: &gix::Repository,
    oid: gix::ObjectId,
) -> Result<Option<gix::ObjectId>, gix::object::peel::to_kind::Error> {
    use gix::object::{find::existing::Error as FindError, peel::to_kind::Error};
    let object = match git.find_object(oid) {
        Ok(object) => object,
        Err(FindError::NotFound { .. }) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match object.peel_to_kind(gix::object::Kind::Commit) {
        Ok(commit) => Ok(Some(commit.id)),
        Err(Error::NotFound { .. } | Error::FindExistingObject(FindError::NotFound { .. })) => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn git_error(error: impl std::error::Error + 'static) -> ImportError {
    git_error_ref(&error)
}

fn git_error_ref(error: &(dyn std::error::Error + 'static)) -> ImportError {
    match GitSourceIo::from_error(error) {
        Some(io) => io.into(),
        None => ImportError::Git(error.to_string()),
    }
}
