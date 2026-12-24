//! Copy-on-write repository mutation directly over persisted Merkle roots.
//!
//! Mutation deliberately does not reconstruct [`wheat_core::Repository`]. It reads only the top of
//! the effective view's canonical order, from the lowest position the mutation touches: a change
//! created on top reads none of the history below it, and revising a change reads the changes from
//! it up. Trees are inspected one edited path at a time and all tree/map/set updates are
//! copy-on-write.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use thiserror::Error;
use wheat_core::*;

use crate::{
    ApplicationMapStore, ConflictSetStore, ContentSetStore, ContentStore, ImmutableObjectStore,
    MerkleTreeError, MerkleTreeStore, PublicationStore, RepositoryHead, RepositoryPublicationError,
    RepositoryPublisher, RepositoryReader, RetainedSetStore, RevisionMapStore, TreeEdit,
};

#[derive(Debug, Error)]
pub enum RepositoryMutationError {
    #[error(transparent)]
    Publication(#[from] RepositoryPublicationError),
    #[error(transparent)]
    Model(#[from] RepositoryError),
    #[error(transparent)]
    Revisions(#[from] crate::RevisionMapError),
    #[error(transparent)]
    Changes(#[from] crate::ChangeMapError),
    #[error(transparent)]
    Applications(#[from] crate::ApplicationMapError),
    #[error(transparent)]
    Collections(#[from] crate::CollectionError),
    #[error(transparent)]
    ContentMap(#[from] crate::ContentMapError),
    #[error(transparent)]
    History(#[from] crate::HistoryMapError),
    #[error(transparent)]
    ViewLineage(#[from] crate::ViewLineageError),
    #[error(transparent)]
    Trees(#[from] MerkleTreeError),
    #[error(transparent)]
    Objects(#[from] crate::ObjectStoreError),
    #[error(transparent)]
    Commit(#[from] crate::CommitWriterError),
    #[error("mutation expected {expected:?}, but current head is {actual:?}")]
    Stale {
        expected: RepositoryHead,
        actual: RepositoryHead,
    },
    #[error("frontier creation requires a proposal with no explicit dependencies")]
    FrontierDependencies,
    #[error("integration needs at least one frontier")]
    NoFrontiers,
    #[error(
        "the revisions of change {change} the frontiers hold do not apply on top of one \
         another: {reason}"
    )]
    RevisionsDoNotCombine { change: ChangeId, reason: String },
    #[error(
        "the frontiers hold {count} revisions of change {change} that went their own ways, \
         and at most {} combine at once; integrate fewer frontiers at a time (--frontier)",
        wheat_core::MAX_COMBINES + 1
    )]
    TooManyRevisions { change: ChangeId, count: usize },
    #[error("a rebase needs at least one change to append")]
    NothingToAppend,
    #[error("appended change {0} must depend exactly on the change before it")]
    AppendedChain(ChangeId),
    #[error("label {name} was to move from view {expected}, but it names {actual:?}")]
    LabelMoved {
        name: String,
        expected: ViewId,
        actual: Option<ViewId>,
    },
}

type Result<T> = std::result::Result<T, RepositoryMutationError>;

/// A sealed, boundedly validated state transition.
pub struct PreparedRepositoryMutation {
    expected: RepositoryHead,
    state: RepositoryStateId,
    resulting_view: ViewId,
    objects: usize,
    added_content: Vec<ContentId>,
    _sealed: (),
}

impl PreparedRepositoryMutation {
    #[must_use]
    pub fn state(&self) -> RepositoryStateId {
        self.state
    }
    #[must_use]
    pub fn resulting_view(&self) -> ViewId {
        self.resulting_view
    }
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.objects
    }
    /// The content the transition adds to what the state requires, each confirmed
    /// stored and intact.
    #[must_use]
    pub fn content_count(&self) -> usize {
        self.added_content.len()
    }

    /// The head whose state this transition starts from, the only one it may replace.
    pub(crate) fn expected(&self) -> RepositoryHead {
        self.expected
    }

    pub(crate) fn require_durable_content(&self, content: &ContentStore) -> Result<()> {
        content
            .require_publication_closure(&self.added_content, false, false)
            .map_err(RepositoryPublicationError::Content)?;
        Ok(())
    }

    /// A transition to `state` that adds no view: the caller stays on `view`.
    pub(crate) fn state_only(
        expected: RepositoryHead,
        state: RepositoryStateId,
        view: ViewId,
    ) -> Self {
        Self {
            expected,
            state,
            resulting_view: view,
            objects: 1,
            added_content: Vec::new(),
            _sealed: (),
        }
    }
}

enum PublicationTarget {
    Durable,
    PrivateStage,
}

pub struct PersistedRepositoryMutator<'a, O, P> {
    pub(crate) objects: &'a O,
    pub(crate) content: &'a ContentStore,
    pub(crate) publications: &'a P,
    publication_target: PublicationTarget,
    application_limits: wheat_core::edit_application::ApplicationLimits,
    progress: Option<&'a dyn CompositionProgress>,
}

/// Told how far a mutation has got composing: of the changes it applies again,
/// from the lowest canonical position it touches up, how many are applied. A
/// revision under a long history recomposes every change above it, which is
/// what takes the time, so this is what a caller shows while it waits.
///
/// Called once when composing starts (`done` 0), once when it ends (`done` =
/// `total`), and between those at most every [`PROGRESS_EVERY_CHANGES`]
/// changes or [`PROGRESS_INTERVAL`], whichever comes first, so reporting never
/// costs a call per change. A mutation that composes more than once (none does
/// today) starts again from 0.
pub trait CompositionProgress: Send + Sync {
    fn composed(&self, done: u64, total: u64);
}

/// Most changes composed between two progress reports.
pub const PROGRESS_EVERY_CHANGES: u64 = 1024;
/// Longest time between two progress reports while changes are being composed.
pub const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);

/// Counts composed changes and reports them to a [`CompositionProgress`] as
/// that trait promises.
pub(crate) struct ProgressTicker<'p> {
    sink: Option<&'p dyn CompositionProgress>,
    total: u64,
    done: u64,
    reported: u64,
    reported_at: Instant,
}

impl<'p> ProgressTicker<'p> {
    pub(crate) fn start(sink: Option<&'p dyn CompositionProgress>, total: usize) -> Self {
        let total = total as u64;
        if let Some(sink) = sink {
            sink.composed(0, total);
        }
        Self {
            sink,
            total,
            done: 0,
            reported: 0,
            reported_at: Instant::now(),
        }
    }

    /// One more change composed.
    pub(crate) fn step(&mut self) {
        if self.sink.is_some() {
            self.step_at(Instant::now());
        }
    }

    fn step_at(&mut self, now: Instant) {
        self.done += 1;
        let Some(sink) = self.sink else {
            return;
        };
        if self.done >= self.total
            || self.done - self.reported >= PROGRESS_EVERY_CHANGES
            || now.saturating_duration_since(self.reported_at) >= PROGRESS_INTERVAL
        {
            sink.composed(self.done, self.total);
            self.reported = self.done;
            self.reported_at = now;
        }
    }
}

/// A conflict-resolution intent over the paths whose edits failed in one exact application.
///
/// A missing value deletes the path. It names every path the conflict's failed edits wrote
/// and no other, as [`wheat_core::check_resolved_paths`] requires: all the failed edits are
/// replaced, so a path left out would silently take the other side.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersistedConflictResolution {
    pub conflict_revision: RevisionId,
    pub application: ApplicationId,
    pub resolved: BTreeMap<String, Option<FileValue>>,
    /// The resolving revision's author, committer, times and note.
    pub metadata: RevisionMetadata,
}

/// A repository opened once by [`PersistedRepositoryMutator::open_authoring`]. It is read with
/// [`PersistedRepositoryMutator::later_edits`] and consumed by
/// [`PersistedRepositoryMutator::revise_changes_in`], which publishes only if the head is still
/// the one it was opened at.
pub struct AuthoringSession {
    pub(crate) expected: RepositoryHead,
    pub(crate) active: Active,
}

/// A repository opened for mutation: its state, the effective view, and the top of the
/// effective view's canonical order, loaded down to position `from` by
/// [`PersistedRepositoryMutator::load_from`].
pub(crate) struct Active {
    pub(crate) state: RepositoryStateRecord,
    pub(crate) effective: ViewRecord,
    /// The canonical position of `placed[0]`; the effective view's size when nothing is loaded.
    pub(crate) from: u64,
    /// The effective view's changes at positions `from` up, in canonical order, each with the
    /// application that composed it.
    pub(crate) placed: Vec<Placed>,
    /// The revision of each loaded change, then of each change the mutation adds or revises.
    pub(crate) revisions: BTreeMap<ChangeId, (RevisionId, RevisionRecord)>,
    /// The loaded changes that depend on each loaded change.
    pub(crate) reverse_dependencies: BTreeMap<ChangeId, BTreeSet<ChangeId>>,
}

/// A change of the effective view's composition and the application that placed it there.
pub(crate) struct Placed {
    pub(crate) change: ChangeId,
    pub(crate) application: ApplicationRecord,
}

impl Active {
    /// The loaded changes at canonical positions `position` up.
    pub(crate) fn order_from(&self, position: u64) -> impl Iterator<Item = ChangeId> + '_ {
        let skip = usize::try_from(position.saturating_sub(self.from)).unwrap_or(usize::MAX);
        self.placed.iter().skip(skip).map(|placed| placed.change)
    }
}

/// How [`PersistedRepositoryMutator::apply`] replays a revision's edits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Replay {
    /// Authoring an ordinary revision where it lands: every edit must apply, and only
    /// generated content and trees are written.
    Author,
    /// Authoring a combined revision: its inputs' edits may already be satisfied where
    /// it lands, as for a reapplied revision, but none may fail.
    AuthorCombined,
    /// Applying a revision: an edit may already be satisfied, and a conflict is written.
    Apply,
}

impl Replay {
    /// Whether an edit whose result is already in place counts as applied.
    #[must_use]
    pub(crate) fn allows_already_satisfied(self) -> bool {
        self != Self::Author
    }
}

/// A replay of a revision's edits: its result, the evidence for each edit that applied,
/// and the evidence for each edit that failed (the conflict's edits; empty when the
/// result is clean).
pub(crate) struct AppliedEdits {
    pub(crate) result: ApplicationResultRecord,
    pub(crate) applied: BTreeMap<EditId, AppliedEditEvidence>,
    pub(crate) failed: BTreeMap<EditId, FailedEditEvidence>,
}

impl AppliedEdits {
    /// The clean resulting tree, or [`RepositoryError::InvalidEdits`] naming each edit
    /// that failed and why.
    pub(crate) fn clean_tree(&self, edits: &BTreeMap<EditId, EditRecord>) -> Result<TreeId> {
        match self.result {
            ApplicationResultRecord::Clean { tree } => Ok(tree),
            ApplicationResultRecord::Conflicted { .. } => Err(RepositoryError::InvalidEdits(
                RejectedEdit::collect(edits, &self.failed),
            )
            .into()),
        }
    }
}

/// A revision waiting to be authored at its spot in the canonical composition.
pub(crate) struct PendingRevision {
    pub(crate) predecessor: Option<RevisionId>,
    pub(crate) dependencies: BTreeSet<ChangeId>,
    pub(crate) metadata: RevisionMetadata,
    pub(crate) edits: RevisionEdits,
}

/// The revision a composition step applies.
pub(crate) struct StepRevision<'a> {
    pub(crate) id: RevisionId,
    pub(crate) generation: u64,
    pub(crate) dependencies: &'a BTreeSet<ChangeId>,
    /// When the revision was committed: where the change goes in the view's history.
    pub(crate) committed_at: Timestamp,
}

#[derive(Default)]
pub(crate) struct Fresh {
    pub(crate) changes: BTreeSet<ChangeObjectId>,
    pub(crate) view_edges: BTreeSet<(ViewId, ViewId)>,
    pub(crate) views: BTreeSet<ViewId>,
    pub(crate) revisions: BTreeSet<RevisionId>,
    pub(crate) applications: BTreeSet<ApplicationId>,
    pub(crate) content: BTreeSet<ContentId>,
    pub(crate) objects: usize,
}

impl<'a, O: ImmutableObjectStore, P: PublicationStore> PersistedRepositoryMutator<'a, O, P> {
    #[must_use]
    pub fn new(objects: &'a O, content: &'a ContentStore, publications: &'a P) -> Self {
        Self {
            objects,
            content,
            publications,
            publication_target: PublicationTarget::Durable,
            application_limits: Default::default(),
            progress: None,
        }
    }

    /// Reports how far composing has got to `progress` (see [`CompositionProgress`]).
    #[must_use]
    pub fn with_progress(mut self, progress: &'a dyn CompositionProgress) -> Self {
        self.progress = Some(progress);
        self
    }

    pub(crate) fn progress_ticker(&self, total: usize) -> ProgressTicker<'a> {
        ProgressTicker::start(self.progress, total)
    }

    /// Replays edits under `limits` instead of the defaults, for history from elsewhere
    /// (a Git pull) whose files the defaults may refuse. Whether an already satisfied
    /// edit counts as applied is still decided per replay.
    #[must_use]
    pub fn with_application_limits(
        mut self,
        limits: wheat_core::edit_application::ApplicationLimits,
    ) -> Self {
        self.application_limits = limits;
        self
    }

    pub async fn create(
        &self,
        expected: RepositoryHead,
        basis_view: ViewId,
        effective_view: ViewId,
        proposal: ChangeProposal,
    ) -> Result<(PreparedRepositoryMutation, RevisionOutcome)> {
        let active = self.open(expected, basis_view, effective_view).await?;
        self.create_opened(expected, active, proposal).await
    }

    /// Create a change on the current graph frontier.
    ///
    /// The proposal must not provide explicit dependencies. Its dependencies are the effective
    /// view's tips: every change no other change in it depends on. This makes the new change
    /// follow the complete active graph while keeping its direct dependency set to the frontier.
    pub async fn create_on_frontier(
        &self,
        expected: RepositoryHead,
        basis_view: ViewId,
        effective_view: ViewId,
        mut proposal: ChangeProposal,
    ) -> Result<(PreparedRepositoryMutation, RevisionOutcome)> {
        let active = self.open(expected, basis_view, effective_view).await?;
        if !proposal.dependencies.is_empty() {
            return Err(RepositoryMutationError::FrontierDependencies);
        }
        let mut tips = crate::ChangeSetStore::new(self.objects)
            .cursor(active.effective.tips)
            .await?;
        while let Some(tip) = tips.next().await? {
            proposal.dependencies.insert(tip);
        }
        self.create_opened(expected, active, proposal).await
    }

    async fn create_opened(
        &self,
        expected: RepositoryHead,
        mut active: Active,
        proposal: ChangeProposal,
    ) -> Result<(PreparedRepositoryMutation, RevisionOutcome)> {
        if RevisionMapStore::new(self.objects)
            .get(active.effective.revisions, proposal.id)
            .await?
            .is_some()
        {
            return Err(RepositoryError::DuplicateChange(proposal.id).into());
        }
        let mut above_dependencies = 0;
        for dependency in &proposal.dependencies {
            let Some(position) = self.position_of(&active, *dependency).await? else {
                return Err(RepositoryError::UnknownDependency(*dependency).into());
            };
            above_dependencies = above_dependencies.max(position + 1);
        }
        validate_initial(&proposal.edits)?;
        // Canonical order places the change at the first position above its dependencies
        // whose change sorts after it, and on top when none does. Only then are the changes
        // from its dependencies up composed again.
        let reader = RepositoryReader::new(self.objects, self.content);
        if reader
            .highest_change_from(&active.effective, above_dependencies)
            .await?
            .is_some_and(|highest| highest > proposal.id)
        {
            self.load_from(&mut active, above_dependencies).await?;
        }
        let mut fresh = Fresh::default();
        let pending = BTreeMap::from([(
            proposal.id,
            PendingRevision {
                predecessor: None,
                dependencies: proposal.dependencies,
                metadata: proposal.revision_metadata,
                edits: proposal.edits,
            },
        )]);
        let (resulting, revised) = self
            .compose_authoring(&mut active, pending, &mut fresh)
            .await?;
        let revision_id = revised[&proposal.id];
        let change = Change {
            id: proposal.id,
            metadata: proposal.metadata,
        };
        let change_id = ChangeObjectId::of_canonical_bytes(&change.canonical_bytes());
        self.objects
            .put_if_absent(change_id.into(), &change.canonical_bytes())
            .await?;
        fresh.objects += 1;
        fresh.changes.insert(change_id);
        active.state.changes = crate::ChangeMapStore::new(self.objects)
            .insert(active.state.changes, proposal.id, change_id)
            .await?;
        // Ensure the lineage records a continuation edge from the previous effective
        // view to the new result.  Composition rebuilds the composed view from the base
        // and records only intra-compose edges (base → result), so when the effective
        // view was already a descendant of the base (e.g. from a prior `change new`),
        // its vertex becomes an orphaned leaf unless we connect it explicitly.
        Self::ensure_continuation_edge(&active, &resulting, &mut fresh);
        let outcome = RevisionOutcome {
            revision_id,
            resulting_view: resulting.id(),
            reapplied: Vec::new(),
        };
        let prepared = self
            .finish(expected, active.state, resulting.id(), fresh)
            .await?;
        Ok((prepared, outcome))
    }

    pub async fn resolve_conflict(
        &self,
        expected: RepositoryHead,
        basis_view: ViewId,
        effective_view: ViewId,
        resolution: PersistedConflictResolution,
    ) -> Result<(PreparedRepositoryMutation, RevisionOutcome)> {
        let active = self.open(expected, basis_view, effective_view).await?;
        let reader = RepositoryReader::new(self.objects, self.content);
        let revision = reader.revision(resolution.conflict_revision).await?;
        let change = revision.change_id;
        let Some(current) = RevisionMapStore::new(self.objects)
            .get(active.effective.revisions, change)
            .await?
        else {
            return Err(RepositoryError::UnknownChange(change).into());
        };
        if current != resolution.conflict_revision {
            return Err(RepositoryError::StaleRevision(change).into());
        }
        let predecessor_edits = self.load_edits(&revision).await?;

        let applications = ApplicationMapStore::new(self.objects);
        let current_application = applications
            .get(active.effective.applications, change)
            .await?;
        if current_application != Some(resolution.application) {
            return Err(RepositoryError::NotConflicted(resolution.conflict_revision).into());
        }
        let application = reader.application(resolution.application).await?;
        if application.revision_id != resolution.conflict_revision {
            return Err(RepositoryError::NotConflicted(resolution.conflict_revision).into());
        }
        let ApplicationResultRecord::Conflicted { conflict, .. } = application.result else {
            return Err(RepositoryError::NotConflicted(resolution.conflict_revision).into());
        };
        let conflict = reader.conflict(conflict).await?;
        let conflict_paths = conflict
            .edits
            .keys()
            .filter_map(|id| predecessor_edits.get(id))
            .map(|edit| edit.path.as_str())
            .collect::<BTreeSet<_>>();
        wheat_core::check_resolved_paths(&conflict_paths, &resolution.resolved)?;
        let conflicted = conflict.edits.keys().copied().collect::<BTreeSet<_>>();

        // Each resolved path is captured from the target's file, replacing every edit the
        // change made to it (`wheat_core::resolution_edits`).
        let trees = MerkleTreeStore::new(self.objects);
        let target = reader.view(application.target_view).await?;
        let mut replacements = BTreeMap::new();
        // `resolved` is keyed by path, so each tree is resolved in one sorted traversal.
        let resolved_paths = resolution
            .resolved
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let before_values = trees.lookup_many(target.tree, &resolved_paths).await?;
        let content_error =
            |error: crate::ContentStoreError| RepositoryError::ContentIo(error.to_string());
        let mut captured_content = crate::ContentWriteBatch::new(self.content);
        let capture_limits = wheat_core::guarded::Limits::default();
        for ((path, after_value), before_value) in resolution.resolved.iter().zip(before_values) {
            if before_value == *after_value {
                continue;
            }
            // A file past the guarded bound on either side changes as a whole, as capture would
            // record it, without being read: the target tree's value is already stored, and the
            // resolved one is confirmed.
            let past_bound = |value: Option<FileValue>| -> Result<bool> {
                Ok(match value {
                    Some(value) => {
                        self.content
                            .logical_length(value.content)
                            .map_err(content_error)?
                            > capture_limits.max_input_bytes as u64
                    }
                    None => false,
                })
            };
            if past_bound(before_value)? || past_bound(*after_value)? {
                if let Some(after) = after_value {
                    self.content.confirm(after.content).map_err(content_error)?;
                }
                if let Some(record) =
                    wheat_core::edit_capture::capture_whole_file(path, before_value, *after_value)
                        .map_err(|error| {
                        RepositoryError::EditApplication(format!("capture: {error:?}"))
                    })?
                {
                    replacements.insert(record.id(), record);
                }
                continue;
            }
            // Resolve and authenticate content before constructing or persisting metadata which
            // refers to it. This also supplies capture without hydrating either tree.
            let before_bytes = before_value
                .map(|value| {
                    self.content
                        .resolve(value.content)
                        .map_err(|error| RepositoryError::ContentIo(error.to_string()))
                })
                .transpose()?;
            let after_bytes = after_value
                .map(|value| {
                    self.content
                        .resolve(value.content)
                        .map_err(|error| RepositoryError::ContentIo(error.to_string()))
                })
                .transpose()?;
            let before = before_value
                .zip(before_bytes.as_ref())
                .map(|(value, content)| wheat_core::edit_capture::FileSnapshot {
                    kind: value.kind,
                    bytes: content.bytes(),
                });
            let after = after_value
                .zip(after_bytes.as_ref())
                .map(|(value, content)| wheat_core::edit_capture::FileSnapshot {
                    kind: value.kind,
                    bytes: content.bytes(),
                });
            let captured = wheat_core::edit_capture::capture_edit(
                path,
                before,
                after,
                None,
                capture_limits,
            )
            .map_err(|error| RepositoryError::EditApplication(format!("capture: {error:?}")))?;
            for content in captured.content.into_values() {
                captured_content
                    .put_verified(content)
                    .map_err(content_error)?;
            }
            replacements.extend(captured.edits);
        }
        captured_content.commit().map_err(content_error)?;

        let revision_edits = wheat_core::resolution_edits(
            &predecessor_edits,
            conflicted,
            resolution.application,
            |path| resolution.resolved.contains_key(path),
            replacements,
        );
        self.revise(
            expected,
            basis_view,
            effective_view,
            change,
            resolution.conflict_revision,
            resolution.metadata,
            revision_edits,
        )
        .await
    }

    pub async fn revise(
        &self,
        expected: RepositoryHead,
        basis_view: ViewId,
        effective_view: ViewId,
        change: ChangeId,
        predecessor: RevisionId,
        metadata: RevisionMetadata,
        edits: RevisionEdits,
    ) -> Result<(PreparedRepositoryMutation, RevisionOutcome)> {
        let request = RevisionRequest {
            predecessor,
            metadata,
            edits,
        };
        let (prepared, outcome) = self
            .revise_changes(
                expected,
                basis_view,
                effective_view,
                BTreeMap::from([(change, request)]),
            )
            .await?;
        let outcome = RevisionOutcome {
            revision_id: outcome.revisions[&change],
            resulting_view: outcome.resulting_view,
            reapplied: outcome.reapplied,
        };
        Ok((prepared, outcome))
    }

    /// Revises several changes in one publication.
    ///
    /// Each new revision is authored at its change's spot: the view after every change before it
    /// in canonical order, including revisions made earlier in this same call. That is what the
    /// workspace shows underneath the change, so work written on top of earlier siblings relies
    /// on them; reapplying the change elsewhere reports a conflict if its edits no longer fit.
    pub async fn revise_changes(
        &self,
        expected: RepositoryHead,
        basis_view: ViewId,
        effective_view: ViewId,
        requests: BTreeMap<ChangeId, RevisionRequest>,
    ) -> Result<(PreparedRepositoryMutation, RevisionsOutcome)> {
        let session = self
            .open_authoring(expected, basis_view, effective_view)
            .await?;
        self.revise_changes_in(session, requests).await
    }

    /// Opens the repository once for an authoring command that reads it before revising it.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn open_authoring(
        &self,
        expected: RepositoryHead,
        basis_view: ViewId,
        effective_view: ViewId,
    ) -> Result<AuthoringSession> {
        Ok(AuthoringSession {
            expected,
            active: self.open(expected, basis_view, effective_view).await?,
        })
    }

    /// [`Self::revise_changes`] on an already opened repository.
    #[tracing::instrument(level = "debug", skip_all, fields(changes = requests.len()))]
    pub async fn revise_changes_in(
        &self,
        session: AuthoringSession,
        requests: BTreeMap<ChangeId, RevisionRequest>,
    ) -> Result<(PreparedRepositoryMutation, RevisionsOutcome)> {
        if requests.is_empty() {
            return Err(RepositoryError::InvalidEditTransition(
                "a revision needs at least one change",
            )
            .into());
        }
        let AuthoringSession {
            expected,
            mut active,
        } = session;
        // A revised change keeps its place, so the changes from the lowest one up are
        // composed again.
        let mut lowest = active.from;
        for change in requests.keys() {
            let Some(position) = self.position_of(&active, *change).await? else {
                return Err(RepositoryError::UnknownChange(*change).into());
            };
            lowest = lowest.min(position);
        }
        self.load_from(&mut active, lowest).await?;
        let mut pending = BTreeMap::new();
        for (change, request) in requests {
            let Some((current, old)) = active.revisions.get(&change) else {
                return Err(RepositoryError::UnknownChange(change).into());
            };
            if *current != request.predecessor {
                return Err(RepositoryError::StaleRevision(change).into());
            }
            let dependencies = old.dependencies.clone();
            let old_edits = self.load_edits(old).await?;
            self.validate_revision_transition(
                change,
                request.predecessor,
                old_edits,
                &request.edits,
                &active,
            )
            .await?;
            pending.insert(
                change,
                PendingRevision {
                    predecessor: Some(request.predecessor),
                    dependencies,
                    metadata: request.metadata,
                    edits: request.edits,
                },
            );
        }
        let revised_changes = pending.keys().copied().collect::<BTreeSet<_>>();
        let mut fresh = Fresh::default();
        let (resulting, revisions) = self
            .compose_authoring(&mut active, pending, &mut fresh)
            .await?;
        Self::ensure_continuation_edge(&active, &resulting, &mut fresh);
        let mut reapplied = BTreeSet::new();
        for change in &revised_changes {
            reapplied.extend(descendants(*change, &active.reverse_dependencies));
        }
        let reapplied = topological(&active.revisions, &reapplied)?
            .into_iter()
            .filter(|id| !revised_changes.contains(id))
            .collect();
        let outcome = RevisionsOutcome {
            revisions,
            resulting_view: resulting.id(),
            reapplied,
        };
        let prepared = self
            .finish(expected, active.state, resulting.id(), fresh)
            .await?;
        Ok((prepared, outcome))
    }

    pub async fn publish(&self, prepared: PreparedRepositoryMutation) -> Result<RepositoryHead> {
        self.publish_moving_label(prepared, None).await
    }

    /// [`Self::publish`], moving `label_move`'s label in the same envelope.
    #[tracing::instrument(level = "debug", skip_all)]
    pub async fn publish_moving_label(
        &self,
        prepared: PreparedRepositoryMutation,
        label_move: Option<&crate::LabelMove>,
    ) -> Result<RepositoryHead> {
        let actual = self
            .publications
            .read()
            .map_err(RepositoryPublicationError::from)?;
        if actual != prepared.expected {
            return Err(RepositoryMutationError::Stale {
                expected: prepared.expected,
                actual,
            });
        }
        let reader = RepositoryReader::new(self.objects, self.content);
        let old = reader.envelope(prepared.expected.envelope).await?;
        let labels = crate::mutation_publication::labels_after(
            self.objects,
            self.content,
            old.labels,
            prepared.state,
            label_move,
        )
        .await?;
        let envelope = RepositoryPublisher::new(self.objects, self.content, self.publications)
            .prepare_envelope_unchecked(prepared.state, labels)
            .await?;
        let proposed = prepared
            .expected
            .next(envelope)
            .map_err(RepositoryPublicationError::from)?;
        if matches!(self.publication_target, PublicationTarget::Durable) {
            crate::structural_admission::AdmittedObjects::new(self.objects)?
                .require_transition(prepared.expected.envelope, proposed.envelope)
                .await?;
            prepared.require_durable_content(self.content)?;
        }
        self.publications
            .compare_and_advance(prepared.expected, proposed)
            .map_err(RepositoryPublicationError::from)?;
        Ok(proposed)
    }

    #[tracing::instrument(name = "open_repository", level = "debug", skip_all)]
    pub(crate) async fn open(
        &self,
        expected: RepositoryHead,
        basis_view: ViewId,
        effective_view: ViewId,
    ) -> Result<Active> {
        let actual = self
            .publications
            .read()
            .map_err(RepositoryPublicationError::from)?;
        if actual != expected {
            return Err(RepositoryMutationError::Stale { expected, actual });
        }
        let reader = RepositoryReader::new(self.objects, self.content);
        let state = reader
            .state(reader.envelope(expected.envelope).await?.state)
            .await?;
        let retained = RetainedSetStore::new(self.objects);
        for view in [basis_view, effective_view] {
            if !retained.contains(state.retained_views, view.into()).await? {
                return Err(RepositoryPublicationError::InvalidReferences(
                    "mutation view is not retained",
                )
                .into());
            }
        }
        let effective = reader.view(effective_view).await?;
        if effective_view != basis_view && !self.descends(&state, &effective, basis_view).await? {
            return Err(RepositoryPublicationError::InvalidReferences(
                "effective view does not descend from basis view",
            )
            .into());
        }
        Ok(Active {
            state,
            effective,
            from: effective.order.size,
            placed: Vec::new(),
            revisions: BTreeMap::new(),
            reverse_dependencies: BTreeMap::new(),
        })
    }

    /// Whether `effective` descends from `basis` in the view lineage.
    ///
    /// Every view has a lineage edge from its composition parent (I1), so the views
    /// `effective` was composed through are its ancestors. The one of the basis's size is
    /// the target of the application at that position, found in O(log n) application
    /// reads along the order index's skip chain, whatever the size of the history.
    /// Anything else (say, a view reached another way) falls back to the forward search,
    /// which is exact but visits the history under the basis.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn descends(
        &self,
        state: &RepositoryStateRecord,
        effective: &ViewRecord,
        basis: ViewId,
    ) -> Result<bool> {
        let reader = RepositoryReader::new(self.objects, self.content);
        let size = reader.view(basis).await?.order.size;
        if let Some((_, application)) = reader.application_at(effective, size).await?
            && application.target_view == basis
        {
            return Ok(true);
        }
        Ok(crate::ViewLineageMapStore::new(self.objects)
            .is_descendant(
                state.view_lineage,
                basis,
                effective.id(),
                crate::ViewLineageLimits::default(),
            )
            .await?)
    }

    /// Loads the effective view's changes from canonical position `position` up, with
    /// their revisions, walking the composition down from the lowest change loaded so
    /// far: one application and one revision read per change not yet loaded.
    #[tracing::instrument(level = "debug", skip_all, fields(position, loaded = active.placed.len()))]
    pub(crate) async fn load_from(&self, active: &mut Active, position: u64) -> Result<()> {
        if position >= active.from {
            return Ok(());
        }
        let reader = RepositoryReader::new(self.objects, self.content);
        let mut next = match active.placed.first() {
            Some(placed) => placed.application.order.previous,
            None => reader.producing_application(&active.effective).await?,
        };
        let mut loaded = Vec::with_capacity(usize::try_from(active.from - position).unwrap_or(0));
        while active.from > position {
            let id = next.ok_or(RepositoryError::InvalidRepositoryState(
                "effective view's composition ends early",
            ))?;
            let application = reader.application(id).await?;
            if application.order.position + 1 != active.from {
                return Err(RepositoryError::InvalidRepositoryState(
                    "application position does not follow its composition",
                )
                .into());
            }
            let revision = reader.revision(application.revision_id).await?;
            next = application.order.previous;
            let change = revision.change_id;
            active
                .revisions
                .insert(change, (application.revision_id, revision));
            loaded.push(Placed {
                change,
                application,
            });
            active.from -= 1;
        }
        loaded.reverse();
        loaded.append(&mut active.placed);
        active.placed = loaded;
        active.rebuild_graph();
        Ok(())
    }

    /// The canonical position of `change` in the effective view, none when it doesn't
    /// select it.
    pub(crate) async fn position_of(
        &self,
        active: &Active,
        change: ChangeId,
    ) -> Result<Option<u64>> {
        let Some(application) = ApplicationMapStore::new(self.objects)
            .get(active.effective.applications, change)
            .await?
        else {
            return Ok(None);
        };
        let reader = RepositoryReader::new(self.objects, self.content);
        Ok(Some(reader.application(application).await?.order.position))
    }

    /// Authors every pending revision at its change's spot while composing all active changes.
    ///
    /// A change's spot is the view after every change before it in canonical order. Pending
    /// changes that are new join the canonical order through their dependencies; revised changes
    /// keep theirs, so the order of the others is unchanged. Each authored revision's edits must
    /// apply cleanly at its spot. Returns the composed view and the new revision of each pending
    /// change, which also replaces it in `active`.
    ///
    /// Only the loaded changes are ordered again, so every pending change's spot must be at or
    /// above `active.from`. Canonical order picks the changes below that position as before, and
    /// from there orders the rest as if the ones below were all there is.
    pub(crate) async fn compose_authoring(
        &self,
        active: &mut Active,
        pending: BTreeMap<ChangeId, PendingRevision>,
        fresh: &mut Fresh,
    ) -> Result<(ViewRecord, BTreeMap<ChangeId, RevisionId>)> {
        self.compose_authoring_at(active, pending, &BTreeMap::new(), fresh)
            .await
    }

    /// [`Self::compose_authoring`], except that a pending revision named in `authored_at`
    /// is authored where it was before rather than at its new spot: against that view,
    /// with that resulting tree. Its edits are unchanged, so it still replays cleanly
    /// there, and its application at the new spot may record a conflict like any
    /// reapplied revision's.
    #[tracing::instrument(level = "debug", skip_all, fields(pending = pending.len()))]
    pub(crate) async fn compose_authoring_at(
        &self,
        active: &mut Active,
        mut pending: BTreeMap<ChangeId, PendingRevision>,
        authored_at: &BTreeMap<ChangeId, (ViewId, TreeId)>,
        fresh: &mut Fresh,
    ) -> Result<(ViewRecord, BTreeMap<ChangeId, RevisionId>)> {
        let all = active
            .revisions
            .keys()
            .chain(pending.keys())
            .copied()
            .collect::<BTreeSet<_>>();
        let order = topological_by(&all, |change| {
            pending
                .get(change)
                .map(|revision| &revision.dependencies)
                .or_else(|| active.revisions.get(change).map(|(_, r)| &r.dependencies))
        })?;
        let prefix = unchanged_prefix(active, &order, &pending);
        let mut view = self.prefix_view(active, prefix).await?;
        let mut authored = BTreeMap::new();
        let mut progress = self.progress_ticker(order.len().saturating_sub(prefix));
        for change in order.into_iter().skip(prefix) {
            let (revision_id, generation, dependencies, committed_at, edits) =
                if let Some(revision) = pending.remove(&change) {
                    let (authored_against, tree) = match authored_at.get(&change) {
                        Some(position) => *position,
                        None => {
                            let preliminary = self
                                .apply(&view, &revision.edits.edits, fresh, Replay::Author)
                                .await?;
                            (view.id(), preliminary.clean_tree(&revision.edits.edits)?)
                        }
                    };
                    let generation = match revision.predecessor {
                        None => 0,
                        Some(predecessor) => {
                            let parent = match active.revisions.get(&change) {
                                Some((id, record)) if *id == predecessor => record.generation,
                                _ => {
                                    RepositoryReader::new(self.objects, self.content)
                                        .revision(predecessor)
                                        .await?
                                        .generation
                                }
                            };
                            generation_after([parent])?
                        }
                    };
                    let record = RevisionRecord {
                        change_id: change,
                        metadata: revision.metadata,
                        predecessor: revision.predecessor,
                        combines: BTreeSet::new(),
                        generation,
                        dependencies: revision.dependencies,
                        authored_against,
                        edits: revision.edits.edits.keys().copied().collect(),
                        transition: revision.edits.transition,
                        resulting_tree: tree,
                    };
                    self.persist_edits(&revision.edits.edits, fresh).await?;
                    let revision_id = self.put_revision(&record, fresh).await?;
                    let dependencies = record.dependencies.clone();
                    let committed_at = record.metadata.committed_at;
                    active.revisions.insert(change, (revision_id, record));
                    authored.insert(change, revision_id);
                    (
                        revision_id,
                        generation,
                        dependencies,
                        committed_at,
                        revision.edits.edits,
                    )
                } else {
                    let (revision_id, revision) = &active.revisions[&change];
                    (
                        *revision_id,
                        revision.generation,
                        revision.dependencies.clone(),
                        revision.metadata.committed_at,
                        self.load_edits(revision).await?,
                    )
                };
            view = self
                .apply_step(
                    view,
                    change,
                    StepRevision {
                        id: revision_id,
                        generation,
                        dependencies: &dependencies,
                        committed_at,
                    },
                    &edits,
                    fresh,
                )
                .await?;
            progress.step();
        }
        active.rebuild_graph();
        Ok((view, authored))
    }

    /// The view below the loaded change at index `prefix`, or the effective view when
    /// `prefix` is past them.
    ///
    /// The target of that change's application is precisely that intermediate view, so no
    /// edit or tree below it needs to be read.
    #[tracing::instrument(level = "debug", skip_all, fields(prefix))]
    async fn prefix_view(&self, active: &Active, prefix: usize) -> Result<ViewRecord> {
        match active.placed.get(prefix) {
            None => Ok(active.effective),
            Some(placed) => Ok(RepositoryReader::new(self.objects, self.content)
                .view(placed.application.target_view)
                .await?),
        }
    }

    /// Applies one change's revision `step` onto `view` and records the resulting view.
    #[tracing::instrument(level = "debug", skip_all, fields(change = %change))]
    pub(crate) async fn apply_step(
        &self,
        view: ViewRecord,
        change: ChangeId,
        step: StepRevision<'_>,
        edits: &BTreeMap<EditId, EditRecord>,
        fresh: &mut Fresh,
    ) -> Result<ViewRecord> {
        let StepRevision {
            id: revision_id,
            generation,
            dependencies,
            committed_at,
        } = step;
        let order =
            view.order
                .then(change, generation)
                .ok_or(RepositoryError::InvalidRepositoryState(
                    "view weight overflow",
                ))?;
        let replay = self.apply(&view, edits, fresh, Replay::Apply).await?;
        let application = ApplicationRecord {
            revision_id,
            target_view: view.id(),
            order: RepositoryReader::new(self.objects, self.content)
                .application_order(&view, change)
                .await?,
            result: replay.result,
            applied: replay.applied,
        };
        let application_id = application.id();
        self.objects
            .put_if_absent(application_id.into(), &application.canonical_bytes())
            .await?;
        fresh.objects += 1;
        fresh.applications.insert(application_id);
        let tree = match application.result {
            ApplicationResultRecord::Clean { tree } => tree,
            ApplicationResultRecord::Conflicted { partial_tree, .. } => partial_tree,
        };
        let revision_root = RevisionMapStore::new(self.objects)
            .insert(view.revisions, change, revision_id)
            .await?;
        let application_root = ApplicationMapStore::new(self.objects)
            .insert(view.applications, change, application_id)
            .await?;
        let conflict_root = match application.result {
            ApplicationResultRecord::Conflicted { conflict, .. } => {
                ConflictSetStore::new(self.objects)
                    .insert(view.unresolved_conflicts, conflict)
                    .await?
            }
            ApplicationResultRecord::Clean { .. } => view.unresolved_conflicts,
        };
        let content = self
            .update_visible_content(view.required_content, edits, tree, &view, fresh)
            .await?;
        let tips = crate::ChangeSetStore::new(self.objects)
            .after(view.tips, change, dependencies)
            .await?;
        let history = crate::HistoryMapStore::new(self.objects)
            .insert(
                view.history,
                HistoryKey::new(committed_at.seconds, change),
                application_id,
            )
            .await?;
        let parent = view.id();
        let next = ViewRecord {
            tree,
            revisions: revision_root,
            applications: application_root,
            unresolved_conflicts: conflict_root,
            required_content: content,
            tips,
            history,
            order,
        };
        self.put_view(&next, fresh).await?;
        if parent != next.id() {
            fresh.view_edges.insert((parent, next.id()));
        }
        Ok(next)
    }

    /// Record a lineage edge from the prior effective view to the new composed result so that the
    /// prior effective view is no longer a leaf frontier.
    ///
    /// Composition rebuilds the result from the view below the first change that differs, and only
    /// records edges between the views it composes. That view may be below the effective view, and
    /// even below the basis when a change the basis holds is revised, which would leave the result
    /// outside the basis's descendants and the old effective view an orphaned leaf. This explicit
    /// continuation edge connects the two, maintaining a single-frontier chain.
    pub(crate) fn ensure_continuation_edge(
        active: &Active,
        resulting: &ViewRecord,
        fresh: &mut Fresh,
    ) {
        let effective_id = active.effective.id();
        let resulting_id = resulting.id();
        if effective_id != resulting_id {
            fresh.view_edges.insert((effective_id, resulting_id));
        }
    }

    #[tracing::instrument(level = "debug", skip_all, fields(edits = revision.edits.len()))]
    pub(crate) async fn load_edits(
        &self,
        revision: &RevisionRecord,
    ) -> Result<BTreeMap<EditId, EditRecord>> {
        let reader = RepositoryReader::new(self.objects, self.content);
        let mut edits = BTreeMap::new();
        for id in &revision.edits {
            edits.insert(*id, reader.edit(*id).await?);
        }
        Ok(edits)
    }

    #[tracing::instrument(name = "apply_revision", level = "debug", skip_all, fields(edits = edits.len()))]
    pub(crate) async fn apply(
        &self,
        target: &ViewRecord,
        edits: &BTreeMap<EditId, EditRecord>,
        fresh: &mut Fresh,
        replay: Replay,
    ) -> Result<AppliedEdits> {
        let trees = MerkleTreeStore::new(self.objects);
        let paths = edit_paths(edits);
        let mut flat = Tree::new();
        for (path, value) in paths
            .iter()
            .zip(trees.lookup_many(target.tree, &paths).await?)
        {
            if let Some(value) = value {
                flat.insert((*path).to_owned(), value);
            }
        }
        let before = flat.clone();
        let limits = wheat_core::edit_application::ApplicationLimits {
            allow_already_satisfied: replay.allows_already_satisfied(),
            ..self.application_limits
        };
        let output = wheat_core::edit_application::apply_edits(
            &flat,
            edits.iter().map(|(id, edit)| (*id, edit.clone())),
            wheat_core::FromContentIo(self.content),
            limits,
        )
        .map_err(|error| RepositoryError::EditApplication(format!("{error:?}")))?;
        // One application can generate a blob per guarded path; retain them in bounded batches
        // rather than one durable write each.
        let content_error =
            |error: crate::ContentStoreError| RepositoryError::ContentIo(error.to_string());
        let mut generated = crate::ContentWriteBatch::new(self.content);
        for (id, content) in &output.generated_content {
            generated
                .put_verified(content.borrowed())
                .map_err(content_error)?;
            fresh.content.insert(*id);
        }
        generated.commit().map_err(content_error)?;
        let mut tree_edits = Vec::new();
        for path in before
            .keys()
            .chain(output.tree.keys())
            .collect::<BTreeSet<_>>()
        {
            if before.get(path) != output.tree.get(path) {
                tree_edits.push(TreeEdit {
                    path: path_components(path),
                    value: output.tree.get(path).copied(),
                });
            }
        }
        // A final-tree update, so a directory that becomes a file (or the reverse)
        // in one revision works: its removals and its new entry land together.
        let tree = trees.apply_final_edits(target.tree, &tree_edits).await?;
        let mut applied = BTreeMap::new();
        let mut failed = BTreeMap::new();
        for (id, outcome) in output.outcomes {
            let target_value = before.get(&edits[&id].path).copied();
            match outcome {
                wheat_core::edit_application::ApplicationOutcome::Applied { read, write } => {
                    applied.insert(
                        id,
                        AppliedEditEvidence {
                            target: target_value,
                            read: read.map(byte_range),
                            write: write.map(byte_range),
                        },
                    );
                }
                wheat_core::edit_application::ApplicationOutcome::AlreadySatisfied { read } => {
                    applied.insert(
                        id,
                        AppliedEditEvidence {
                            target: target_value,
                            read: read.map(byte_range),
                            write: None,
                        },
                    );
                }
                outcome => {
                    let reason = match outcome {
                        wheat_core::edit_application::ApplicationOutcome::NoMatch => EditFailure::NoMatch,
                        wheat_core::edit_application::ApplicationOutcome::Ambiguous => EditFailure::Ambiguous,
                        wheat_core::edit_application::ApplicationOutcome::Interference { with } => EditFailure::Interference { with: with.into_iter().collect() },
                        wheat_core::edit_application::ApplicationOutcome::KindMismatch { .. } => EditFailure::KindMismatch,
                        wheat_core::edit_application::ApplicationOutcome::ExpectedFileMismatch { .. } => EditFailure::ExpectedFileMismatch,
                        wheat_core::edit_application::ApplicationOutcome::Applied { .. }
                        | wheat_core::edit_application::ApplicationOutcome::AlreadySatisfied { .. } => unreachable!(),
                    };
                    if let Some(value) = target_value {
                        fresh.content.insert(value.content);
                    }
                    failed.insert(
                        id,
                        FailedEditEvidence {
                            target: target_value,
                            reason,
                        },
                    );
                }
            }
        }
        let (result, failed) = if failed.is_empty() {
            (ApplicationResultRecord::Clean { tree }, failed)
        } else {
            let conflict = Conflict::new(target.id(), failed);
            if replay == Replay::Apply {
                self.objects
                    .put_if_absent(conflict.id.into(), &conflict.canonical_bytes())
                    .await?;
                fresh.objects += 1;
            }
            (
                ApplicationResultRecord::Conflicted {
                    partial_tree: tree,
                    conflict: conflict.id,
                },
                conflict.edits,
            )
        };
        Ok(AppliedEdits {
            result,
            applied,
            failed,
        })
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn update_visible_content(
        &self,
        old: ContentMapId,
        edits: &BTreeMap<EditId, EditRecord>,
        new_tree: TreeId,
        old_view: &ViewRecord,
        fresh: &mut Fresh,
    ) -> Result<ContentMapId> {
        let trees = MerkleTreeStore::new(self.objects);
        let paths = edit_paths(edits);
        let befores = trees.lookup_many(old_view.tree, &paths).await?;
        let afters = trees.lookup_many(new_tree, &paths).await?;
        let mut touched = Vec::new();
        for (before, after) in befores.into_iter().zip(afters) {
            if before != after {
                if let Some(value) = after {
                    fresh.content.insert(value.content);
                }
                touched.push((before, after));
            }
        }
        // The map counts the tree entries naming each blob, so a blob still named at an
        // untouched path keeps a positive count after its touched path changes.
        Ok(crate::commit_content::update_content(self.objects, old, touched).await?)
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn put_view(&self, view: &ViewRecord, fresh: &mut Fresh) -> Result<()> {
        self.objects
            .put_if_absent(view.id().into(), &view.canonical_bytes())
            .await?;
        fresh.objects += 1;
        fresh.views.insert(view.id());
        Ok(())
    }
    pub(crate) async fn put_revision(
        &self,
        revision: &RevisionRecord,
        fresh: &mut Fresh,
    ) -> Result<RevisionId> {
        let id = revision.id();
        self.objects
            .put_if_absent(id.into(), &revision.canonical_bytes())
            .await?;
        fresh.objects += 1;
        fresh.revisions.insert(id);
        Ok(id)
    }
    #[tracing::instrument(level = "debug", skip_all, fields(edits = edits.len()))]
    pub(crate) async fn persist_edits(
        &self,
        edits: &BTreeMap<EditId, EditRecord>,
        fresh: &mut Fresh,
    ) -> Result<()> {
        for (id, edit) in edits {
            self.objects
                .put_if_absent((*id).into(), &edit.canonical_bytes())
                .await?;
            fresh.objects += 1;
            match &edit.operation {
                EditOperation::GuardedText {
                    before,
                    expected,
                    replacement,
                    after,
                    ..
                } => fresh
                    .content
                    .extend([*before, *expected, *replacement, *after]),
                EditOperation::ExactFile {
                    expected,
                    replacement,
                } => fresh
                    .content
                    .extend(expected.iter().chain(replacement).map(|v| v.content)),
            }
        }
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all)]
    async fn validate_revision_transition(
        &self,
        change: ChangeId,
        predecessor: RevisionId,
        old: BTreeMap<EditId, EditRecord>,
        edits: &RevisionEdits,
        active: &Active,
    ) -> Result<()> {
        edits
            .validate()
            .map_err(|_| RepositoryError::InvalidEditTransition("invalid local edit selection"))?;
        let old_ids = old.keys().copied().collect::<BTreeSet<_>>();
        if old_ids
            != edits
                .transition
                .preserved
                .union(&edits.transition.removed)
                .copied()
                .collect()
            || edits
                .transition
                .preserved
                .iter()
                .any(|id| old.get(id) != edits.edits.get(id))
        {
            return Err(
                RepositoryError::InvalidEditTransition("predecessor edit partition").into(),
            );
        }
        let applications = ApplicationMapStore::new(self.objects);
        let reader = RepositoryReader::new(self.objects, self.content);
        for evidence in &edits.transition.resolutions {
            let current = applications
                .get(active.effective.applications, change)
                .await?;
            if current != Some(evidence.application) {
                return Err(RepositoryError::InvalidEditTransition(
                    "resolution application is not current for the change",
                )
                .into());
            }
            let app = reader.application(evidence.application).await?;
            if app.revision_id != predecessor {
                return Err(RepositoryError::InvalidEditTransition(
                    "resolution application is not current for the change",
                )
                .into());
            }
            let ApplicationResultRecord::Conflicted { conflict, .. } = app.result else {
                return Err(RepositoryError::InvalidEditTransition(
                    "resolution application is not conflicted",
                )
                .into());
            };
            let conflict = reader.conflict(conflict).await?;
            if !evidence
                .conflicted_edits
                .is_subset(&conflict.edits.keys().copied().collect())
            {
                return Err(RepositoryError::InvalidEditTransition(
                    "resolution conflicted edits were not failed",
                )
                .into());
            }
        }
        Ok(())
    }

    #[tracing::instrument(name = "finish_mutation", level = "debug", skip_all)]
    pub(crate) async fn finish(
        &self,
        expected: RepositoryHead,
        old: RepositoryStateRecord,
        resulting_view: ViewId,
        fresh: Fresh,
    ) -> Result<PreparedRepositoryMutation> {
        // A recomposed change's values are fresh again, but content the old state
        // already requires was confirmed when it first became required and stays stored
        // while it is. Only what this mutation adds is confirmed: a revision under a
        // long history costs the content it writes, not a blob read per change above it.
        let mut added = Vec::new();
        let required = ContentSetStore::new(self.objects);
        for id in &fresh.content {
            if !required.contains(old.required_content, *id).await? {
                added.push(*id);
            }
        }
        tracing::debug_span!("resolve_fresh_content", count = added.len())
            .in_scope(|| {
                self.content
                    .require_publication_closure(&added, false, true)
            })
            .map_err(RepositoryPublicationError::Content)?;
        let retained = RetainedSetStore::new(self.objects);
        let retained_changes = retained
            .update_batch(
                old.retained_changes,
                fresh.changes.iter().map(|id| ((*id).into(), true)),
            )
            .await?;
        let retained_views = retained
            .update_batch(
                old.retained_views,
                fresh.views.iter().map(|id| ((*id).into(), true)),
            )
            .await?;
        let retained_revisions = retained
            .update_batch(
                old.retained_revisions,
                fresh.revisions.iter().map(|id| ((*id).into(), true)),
            )
            .await?;
        let retained_applications = retained
            .update_batch(
                old.retained_applications,
                fresh.applications.iter().map(|id| ((*id).into(), true)),
            )
            .await?;
        let required_content = ContentSetStore::new(self.objects)
            .update_batch(
                old.required_content,
                fresh.content.iter().map(|id| (*id, true)),
            )
            .await?;
        let view_lineage = crate::ViewLineageMapStore::new(self.objects)
            .insert_edges(old.view_lineage, fresh.view_edges.iter().copied())
            .await?;
        let state = RepositoryStateRecord {
            base_view: old.base_view,
            changes: old.changes,
            view_lineage,
            required_content,
            retained_changes,
            retained_views,
            retained_revisions,
            retained_applications,
            projected_commits: old.projected_commits,
        };
        self.objects
            .put_if_absent(state.id().into(), &state.canonical_bytes())
            .await?;
        Ok(PreparedRepositoryMutation {
            expected,
            state: state.id(),
            resulting_view,
            objects: fresh.objects + 1,
            added_content: added,
            _sealed: (),
        })
    }
}

pub(crate) fn validate_initial(edits: &RevisionEdits) -> Result<()> {
    edits
        .validate()
        .map_err(|_| RepositoryError::InvalidEditTransition("invalid local edit selection"))?;
    if !edits.transition.preserved.is_empty()
        || !edits.transition.removed.is_empty()
        || !edits.transition.subsumed.is_empty()
        || !edits.transition.resolutions.is_empty()
        || edits.transition.added != edits.edits.keys().copied().collect()
    {
        return Err(RepositoryError::InvalidEditTransition(
            "initial revision has predecessor lineage",
        )
        .into());
    }
    Ok(())
}

fn path_components(path: &str) -> Vec<String> {
    path.split('/').map(str::to_owned).collect()
}

/// The distinct paths `edits` touch, sorted so one tree traversal resolves them all.
fn edit_paths(edits: &BTreeMap<EditId, EditRecord>) -> Vec<&str> {
    edits
        .values()
        .map(|edit| edit.path.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
fn byte_range(range: std::ops::Range<usize>) -> ByteRange {
    ByteRange {
        start: range.start as u64,
        end: range.end as u64,
    }
}

impl Active {
    fn rebuild_graph(&mut self) {
        self.reverse_dependencies.clear();
        for change in self.revisions.keys() {
            self.reverse_dependencies.entry(*change).or_default();
        }
        for (child, (_, revision)) in &self.revisions {
            for dependency in &revision.dependencies {
                self.reverse_dependencies
                    .entry(*dependency)
                    .or_default()
                    .insert(*child);
            }
        }
    }
}

/// The number of leading changes in `order` that the loaded composition already applied with
/// the same revision at the same position. Pending changes are never part of it.
fn unchanged_prefix(
    active: &Active,
    order: &[ChangeId],
    pending: &BTreeMap<ChangeId, PendingRevision>,
) -> usize {
    order
        .iter()
        .zip(&active.placed)
        .take_while(|(new, old)| {
            **new == old.change
                && !pending.contains_key(new)
                && active.revisions.get(new).map(|(revision, _)| revision)
                    == Some(&old.application.revision_id)
        })
        .count()
}

/// The generation of a revision whose parents have `parents`' generations.
pub(crate) fn generation_after(parents: impl IntoIterator<Item = u64>) -> Result<u64> {
    Ok(
        next_generation(parents).ok_or(RepositoryError::InvalidRepositoryState(
            "revision generation overflow",
        ))?,
    )
}

pub(crate) fn topological(
    records: &BTreeMap<ChangeId, (RevisionId, RevisionRecord)>,
    selected: &BTreeSet<ChangeId>,
) -> Result<Vec<ChangeId>> {
    topological_by(selected, |id| {
        records.get(id).map(|(_, record)| &record.dependencies)
    })
}

/// Canonical order of `selected`: dependencies first, ties broken by the lowest change id.
pub(crate) fn topological_by<'a>(
    selected: &BTreeSet<ChangeId>,
    dependencies_of: impl Fn(&ChangeId) -> Option<&'a BTreeSet<ChangeId>>,
) -> Result<Vec<ChangeId>> {
    let mut remaining = BTreeMap::new();
    let mut reverse: BTreeMap<ChangeId, Vec<ChangeId>> = BTreeMap::new();
    for id in selected {
        let Some(dependencies) = dependencies_of(id) else {
            return Err(RepositoryError::UnknownDependency(*id).into());
        };
        remaining.insert(*id, dependencies.intersection(selected).count());
        for dependency in dependencies.intersection(selected) {
            reverse.entry(*dependency).or_default().push(*id);
        }
    }
    let mut ready = remaining
        .iter()
        .filter_map(|(id, count)| (*count == 0).then_some(*id))
        .collect::<BTreeSet<_>>();
    let mut ordered = Vec::with_capacity(selected.len());
    while let Some(id) = ready.pop_first() {
        ordered.push(id);
        if let Some(children) = reverse.get(&id) {
            for child in children {
                let count = remaining.get_mut(child).expect("selected child");
                *count -= 1;
                if *count == 0 {
                    ready.insert(*child);
                }
            }
        }
    }
    if ordered.len() != selected.len() {
        return Err(RepositoryError::InvalidRepositoryState("dependency cycle").into());
    }
    Ok(ordered)
}

pub(crate) fn descendants(
    root: ChangeId,
    reverse: &BTreeMap<ChangeId, BTreeSet<ChangeId>>,
) -> BTreeSet<ChangeId> {
    let mut found = BTreeSet::from([root]);
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        if let Some(children) = reverse.get(&id) {
            for child in children {
                if found.insert(*child) {
                    pending.push(*child);
                }
            }
        }
    }
    found
}

impl<'a, S: crate::RepositoryStore>
    PersistedRepositoryMutator<'a, crate::RepositoryStage<S>, crate::PrivateStageHead>
{
    /// Publish only to the stage's in-memory tip. This cannot publish to a
    /// durable head store or produce durable publication authority.
    #[must_use]
    pub fn new_private_stage(
        stage: &'a crate::RepositoryStage<S>,
        tip: &'a crate::PrivateStageHead,
    ) -> Self {
        let mut mutator = Self::new(stage, stage.content(), tip);
        mutator.publication_target = PublicationTarget::PrivateStage;
        mutator
    }
}

#[cfg(test)]
mod progress_tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Recorded(Mutex<Vec<(u64, u64)>>);

    impl CompositionProgress for Recorded {
        fn composed(&self, done: u64, total: u64) {
            self.0.lock().unwrap().push((done, total));
        }
    }

    impl Recorded {
        fn reports(&self) -> Vec<(u64, u64)> {
            self.0.lock().unwrap().clone()
        }
    }

    #[test]
    fn a_fast_composition_reports_every_so_many_changes_and_its_end() {
        let sink = Recorded::default();
        let total = 3 * PROGRESS_EVERY_CHANGES as usize + 5;
        let mut ticker = ProgressTicker::start(Some(&sink), total);
        // The clock never moves, so only the count reports.
        let now = ticker.reported_at;
        for _ in 0..total {
            ticker.step_at(now);
        }
        let total = total as u64;
        assert_eq!(
            sink.reports(),
            vec![
                (0, total),
                (PROGRESS_EVERY_CHANGES, total),
                (2 * PROGRESS_EVERY_CHANGES, total),
                (3 * PROGRESS_EVERY_CHANGES, total),
                (total, total),
            ]
        );
    }

    #[test]
    fn a_slow_composition_reports_once_an_interval_has_passed() {
        let sink = Recorded::default();
        let mut ticker = ProgressTicker::start(Some(&sink), 10);
        let start = ticker.reported_at;
        let half = PROGRESS_INTERVAL / 2;
        // Half an interval per change: a report every second change.
        for step in 1..=10u32 {
            ticker.step_at(start + half * step);
        }
        assert_eq!(
            sink.reports(),
            vec![(0, 10), (2, 10), (4, 10), (6, 10), (8, 10), (10, 10)]
        );
    }

    #[test]
    fn without_a_sink_nothing_is_reported_or_timed() {
        let mut ticker = ProgressTicker::start(None, 5);
        for _ in 0..5 {
            ticker.step();
        }
        assert_eq!(ticker.done, 0, "the step without a sink doesn't count");
    }
}
