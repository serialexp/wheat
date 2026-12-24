//! Group commit: publishes made durable together.
//!
//! A publish is joined onto the head and validated one at a time, as before, but is
//! then made durable together with the publishes accepted around it: one store
//! write and one head compare-and-swap per batch. While one batch is being written,
//! the publishes after it join onto its head (the tentative head), read its objects
//! from memory, and form the next batch. A batch that fails also fails the batch
//! built on it.
//!
//! The head records each publish's receipt in the write that publishes it. A publish
//! sent again with its key (see [`crate::receipt`]) is not accepted a second time: it
//! gets the receipt, or waits for the batch the first sending is in.
//!
//! Once a batch is durable and its publishes have their answers, the embedder's
//! [`PublishHooks::published`] is told about it, before the next batch is written.

use std::{
    collections::HashSet,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::sync::{Mutex, oneshot};
use tracing::{Instrument as _, debug_span, warn};
use wheat_core::{
    ContentId, PublishReceiptRecord, RepositoryEnvelopeId, RepositoryEnvelopeRecord, ViewId,
    ViewLabelManifestRecord,
};
use wheat_store::{
    Arrival, ContentSetStore, ImmutableObjectStore, MergeBudget, PendingPublications,
    PublicationError, RepositoryHead, RepositoryPublicationError, RepositoryReader,
    RepositoryStage, RepositoryStore, RepositoryStoreError, RepositoryUnionError,
    StagedPublication, StoredWrite,
};

use crate::error_text::chain;
use crate::hooks::{Announcement, ProposedPublish, PublishHooks, Published, PublishedBatch};
use crate::naming::{ContentNaming, Named};
use crate::receipt::{PublishKey, Recorded};
use crate::registry::RepositoryEntry;

/// Times a batch retries its compare-and-swap when another process sharing the
/// store moved the head in between. Batches through this server take turns, so they
/// never cause a retry.
const MAX_COMMIT_ATTEMPTS: usize = 16;

/// Most objects, and separately most bytes, a batch's re-join stages before writing
/// them early.
const REJOIN_STAGED_OBJECTS: usize = 65_536;
const REJOIN_STAGED_BYTES: usize = 64 * 1024 * 1024;

/// Why a publish accepted into a batch was not published.
#[derive(Clone, Debug)]
pub enum CommitFailure {
    /// The head moved in a way the publish cannot be joined with: the client must
    /// fetch and publish again.
    Stale {
        head: RepositoryHead,
        message: String,
    },
    /// The batch joined with the head is not a valid transition.
    Rejected {
        head: RepositoryHead,
        message: String,
    },
    /// Storing the batch or advancing the head failed.
    Failed {
        head: RepositoryHead,
        message: String,
    },
    /// The head could not be read.
    Internal(String),
}

pub type CommitOutcome = Result<RepositoryHead, CommitFailure>;

/// A repository's publishes waiting to join, and the batches being made durable.
#[derive(Default)]
pub struct GroupCommit {
    state: Mutex<CommitState>,
}

#[derive(Default)]
struct CommitState {
    /// The last accepted publish's envelope while it is not yet durable: what the
    /// next publish joins onto instead of the durable head.
    tentative: Option<RepositoryEnvelopeId>,
    /// The batch being written, readable meanwhile.
    writing: PendingPublications,
    /// The keys of that batch's publishes, and who waits for it.
    writing_keys: Vec<PublishKey>,
    writing_members: Vec<oneshot::Sender<CommitOutcome>>,
    /// Publishes accepted since that batch was taken.
    next: Option<Batch>,
    /// Whether a committer task is running.
    committing: bool,
}

struct Batch {
    /// The envelope the batch's first publish joined onto.
    built_on: RepositoryEnvelopeId,
    /// The last publish's joined envelope: every publish of the batch joined.
    target: RepositoryEnvelopeId,
    /// Whether a forced publish is in the batch, so it must not be re-joined.
    forced: bool,
    publications: PendingPublications,
    /// The keys of the batch's publishes, whose receipts the head records.
    keys: Vec<PublishKey>,
    /// Who waits for the batch: its publishes, and any of them sent again.
    members: Vec<oneshot::Sender<CommitOutcome>>,
    /// The hooks to tell once the batch is durable, and each publication's
    /// announced publish, in `publications` order.
    hooks: Option<Arc<dyn PublishHooks>>,
    announced: Vec<Option<ProposedPublish>>,
    /// What the batch's publishes named and uploaded, when the network is told
    /// ([`crate::naming`]).
    named: Option<Named>,
}

/// A publish accepted into a batch, or one sent again and answered as the first
/// sending was.
pub struct Accepted {
    answer: Answer,
    repeated: bool,
}

enum Answer {
    Waiting(oneshot::Receiver<CommitOutcome>),
    Published(RepositoryHead),
}

impl Accepted {
    fn waiting(receiver: oneshot::Receiver<CommitOutcome>, repeated: bool) -> Self {
        Self {
            answer: Answer::Waiting(receiver),
            repeated,
        }
    }

    /// Whether the publish was sent before with its key, so this is the first
    /// sending's answer.
    pub fn repeated(&self) -> bool {
        self.repeated
    }

    /// Waits for the publish's batch: the head it published, or why it did not.
    pub async fn durable(self) -> CommitOutcome {
        match self.answer {
            Answer::Published(head) => Ok(head),
            Answer::Waiting(receiver) => receiver
                .instrument(debug_span!("publish_durable_wait"))
                .await
                .unwrap_or_else(|_| {
                    Err(CommitFailure::Internal(
                        "publish: the group commit stopped".into(),
                    ))
                }),
        }
    }
}

/// The answer to a publish sent before with `key`, if it was: the head it was
/// published in, by the `durable` head's `receipt` for it, or the batch it waits in.
/// Checked before the publish's transfer, so a retry after the head moved is not
/// refused as stale and sends nothing again.
///
/// The head may be read before this is called. A first sending published since then
/// is no longer waiting in a batch, so it is not found here; [`accept`] reads the
/// head again and finds it.
pub async fn previous(
    entry: &Arc<RepositoryEntry>,
    durable: RepositoryHead,
    receipt: Option<&PublishReceiptRecord>,
    key: &PublishKey,
) -> Result<Option<Accepted>, CommitFailure> {
    let mut turn = entry.commit.state.lock().await;
    turn.previous(receipt, durable, key).transpose()
}

/// Joins `proposed`, built on `expected`, with whatever was accepted since, and
/// accepts it into the next batch, taking what `staged` holds.
///
/// The join is the one a fetch does: the union of both states, with labels merged
/// three ways against `expected`. Only a label both sides moved, or a change
/// recorded differently on each side, refuses the publish as stale. A forced publish
/// is never joined: it replaces exactly the head it names. Each label the publish
/// moves must move forward unless `force_labels`. Refusals report the durable head,
/// the one the client can fetch. `announcement`'s hooks are told about the publish
/// once its batch is durable. `named` is what the publish named and uploaded, named
/// again as its batch commits if that was long ago (see [`crate::naming`]).
///
/// A publish whose key was accepted meanwhile, by another session sending it again,
/// is answered as that one is instead.
#[tracing::instrument(name = "publish_accept", level = "debug", skip_all)]
pub async fn accept<S: RepositoryStore + 'static>(
    entry: &Arc<RepositoryEntry>,
    staged: &Arc<RepositoryStage<S>>,
    key: PublishKey,
    expected: RepositoryEnvelopeId,
    proposed: RepositoryEnvelopeId,
    force: bool,
    force_labels: bool,
    announcement: Option<Announcement>,
    named: Option<Named>,
) -> Result<Accepted, CommitFailure> {
    let check = |durable, current| Check {
        durable,
        current,
        expected,
        proposed,
        force,
        force_labels,
        validated: false,
    };
    accept_checked(entry, staged, key, check, announcement, named).await
}

/// [`accept`] for a forced publish of `proposed` onto `expected` that the caller
/// validated already, as arriving on `expected`, in `staged`: a mirror, which can
/// validate incrementally when the remote's history extends the head, or a restore
/// ([`crate::replace`]). A forced publish is accepted only onto exactly the head it
/// names, so the validation holds.
pub(crate) async fn accept_validated_forced<S: RepositoryStore + 'static>(
    entry: &Arc<RepositoryEntry>,
    staged: &Arc<RepositoryStage<S>>,
    key: PublishKey,
    expected: RepositoryEnvelopeId,
    proposed: RepositoryEnvelopeId,
    named: Option<Named>,
) -> Result<Accepted, CommitFailure> {
    let check = |durable, current| Check {
        durable,
        current,
        expected,
        proposed,
        force: true,
        force_labels: true,
        validated: true,
    };
    accept_checked(entry, staged, key, check, None, named).await
}

/// Accepts the publish `check` makes of the durable head and the current one.
async fn accept_checked<S: RepositoryStore + 'static>(
    entry: &Arc<RepositoryEntry>,
    staged: &Arc<RepositoryStage<S>>,
    key: PublishKey,
    check: impl FnOnce(RepositoryHead, RepositoryEnvelopeId) -> Check,
    announcement: Option<Announcement>,
    named: Option<Named>,
) -> Result<Accepted, CommitFailure> {
    let mut turn = entry
        .commit
        .state
        .lock()
        .instrument(debug_span!("publish_commit_wait"))
        .await;
    let (durable, receipt) = read_receipt(entry, &key).await?;
    if let Some(previous) = turn.previous(receipt.as_ref(), durable, &key) {
        return previous;
    }
    let current = turn.tentative.unwrap_or(durable.envelope);
    let pending = turn.pending();
    let stage = Arc::clone(staged);
    let check = check(durable, current);
    let force = check.force;
    // Joining and validating read the store, so they run on a blocking thread.
    let joined = crate::blocking::drive(move || async move { check.join(&pending, &stage).await })
        .await
        .map_err(|e| CommitFailure::Internal(format!("publish: join and validate: {e}")))??;
    let publication = staged.take().await.map_err(|e| {
        CommitFailure::Internal(format!("publish: take the staged publication: {e}"))
    })?;
    // Nothing above changed the state, so a publish dropped while joining (its client
    // went away) leaves no trace.
    let receiver = turn.accept(
        entry,
        key,
        current,
        joined,
        force,
        publication,
        announcement,
        named,
    );
    Ok(Accepted::waiting(receiver, false))
}

/// Why [`accept_labels`] did not accept a server write.
pub(crate) enum LabelRefusal {
    /// A label is not where the write expects it, on the head it would join onto:
    /// each such label and the view it is at (none when it does not exist).
    Moved {
        head: RepositoryHead,
        labels: Vec<(String, Option<ViewId>)>,
    },
    Failed(CommitFailure),
}

impl From<CommitFailure> for LabelRefusal {
    fn from(failure: CommitFailure) -> Self {
        Self::Failed(failure)
    }
}

/// What a stage built, for [`accept_labels`] to join before it changes labels.
pub(crate) struct Built {
    /// The envelope the stage opened on.
    pub(crate) base: RepositoryEnvelopeId,
    /// The stage's tip: the built state, with `base`'s labels.
    pub(crate) tip: RepositoryEnvelopeId,
    /// What the built state relies on, named.
    pub(crate) named: Option<Named>,
}

/// Accepts a server write of `changes` into the next batch: built in its turn on the
/// head it joins onto (the tentative one while a batch is being written), so each
/// change's `expected` is checked against exactly that head. When a stage `built`
/// the write, its tip is first joined onto that head as a publish from its base is;
/// otherwise the head's state is kept. The new envelope has that state and the head's
/// labels with `changes` made; it is validated as a publish following the head, and
/// each label must move forward unless `force_labels`. Answered as a publish sent
/// again when its key was accepted before. Staged into `staged`.
#[tracing::instrument(name = "server_write_accept", level = "debug", skip_all)]
pub(crate) async fn accept_labels<S: RepositoryStore + 'static>(
    entry: &Arc<RepositoryEntry>,
    staged: &Arc<RepositoryStage<S>>,
    key: PublishKey,
    changes: Arc<Vec<crate::write::LabelChange>>,
    force_labels: bool,
    built: Option<Built>,
) -> Result<Accepted, LabelRefusal> {
    let mut turn = entry
        .commit
        .state
        .lock()
        .instrument(debug_span!("publish_commit_wait"))
        .await;
    let (durable, receipt) = read_receipt(entry, &key).await?;
    if let Some(previous) = turn.previous(receipt.as_ref(), durable, &key) {
        return Ok(previous?);
    }
    let current = turn.tentative.unwrap_or(durable.envelope);
    let pending = turn.pending();
    let stage = Arc::clone(staged);
    let (tip, named) = match built {
        Some(built) => (Some((built.base, built.tip)), built.named),
        None => (None, None),
    };
    let joined = crate::blocking::drive(move || async move {
        build_labels(
            &pending,
            &stage,
            durable,
            current,
            tip,
            &changes,
            force_labels,
        )
        .await
    })
    .await
    .map_err(|e| CommitFailure::Internal(format!("server write: build and validate: {e}")))??;
    let publication = staged.take().await.map_err(|e| {
        CommitFailure::Internal(format!("server write: take the staged write: {e}"))
    })?;
    let receiver = turn.accept(entry, key, current, joined, false, publication, None, named);
    Ok(Accepted::waiting(receiver, false))
}

/// `current`, with the stage's `built` tip (built on its base) joined onto it, and
/// with `changes` made to its labels; staged into `staged` and validated as following
/// `current`.
async fn build_labels<S: RepositoryStore>(
    pending: &PendingPublications,
    staged: &RepositoryStage<S>,
    durable: RepositoryHead,
    current: RepositoryEnvelopeId,
    built: Option<(RepositoryEnvelopeId, RepositoryEnvelopeId)>,
    changes: &[crate::write::LabelChange],
    force_labels: bool,
) -> Result<RepositoryEnvelopeId, LabelRefusal> {
    let internal = |what: &str, e: &dyn std::fmt::Display| {
        CommitFailure::Internal(format!("server write: {what}: {e}"))
    };
    let view = pending.over(staged);
    let reader = RepositoryReader::new(&view, view.content());
    // The tip keeps its base's labels, so the join has the current head's labels: the
    // ones each change's `expected` is checked against.
    let onto = match built {
        None => current,
        Some((base, tip)) if base == current => tip,
        Some((base, tip)) => reader
            .union_envelopes(Some(base), tip, current)
            .instrument(debug_span!("server_write_join"))
            .await
            .map_err(|e| join_failure(e, durable))?,
    };
    let envelope = reader
        .envelope(onto)
        .await
        .map_err(|e| internal("read the joined envelope", &e))?;
    let mut labels = reader
        .view_label_manifest(envelope.labels)
        .await
        .map_err(|e| internal("read the current labels", &e))?
        .labels;
    let moved: Vec<_> = changes
        .iter()
        .filter_map(|change| {
            let actual = labels.get(&change.name).map(|label| label.view);
            (!change.expected.admits(actual)).then(|| (change.name.clone(), actual))
        })
        .collect();
    if !moved.is_empty() {
        return Err(LabelRefusal::Moved {
            head: durable,
            labels: moved,
        });
    }
    for change in changes {
        match &change.new {
            Some(label) => labels.insert(change.name.clone(), label.clone()),
            None => labels.remove(&change.name),
        };
    }
    let manifest = ViewLabelManifestRecord::new(labels).map_err(|e| CommitFailure::Rejected {
        head: durable,
        message: format!("the labels are not valid: {e}"),
    })?;
    let proposed = RepositoryEnvelopeRecord {
        state: envelope.state,
        labels: manifest.id(),
    };
    for (id, bytes) in [
        (manifest.id().into(), manifest.canonical_bytes()),
        (proposed.id().into(), proposed.canonical_bytes()),
    ] {
        staged
            .put_if_absent(id, &bytes)
            .await
            .map_err(|e| internal("stage the new envelope", &e))?;
    }
    let check = Check {
        durable,
        current,
        expected: current,
        proposed: proposed.id(),
        force: false,
        force_labels,
        validated: false,
    };
    Ok(check.join(pending, staged).await?)
}

/// What [`accept`] joins and validates, against the head it read.
struct Check {
    durable: RepositoryHead,
    current: RepositoryEnvelopeId,
    expected: RepositoryEnvelopeId,
    proposed: RepositoryEnvelopeId,
    force: bool,
    force_labels: bool,
    /// The caller validated `proposed` as arriving on `expected`, for a forced
    /// publish, which joins only onto exactly `expected`.
    validated: bool,
}

impl Check {
    /// `proposed` joined with `current`, read beneath `pending` and `staged`, once it
    /// is valid to follow it.
    async fn join<S: RepositoryStore>(
        &self,
        pending: &PendingPublications,
        staged: &RepositoryStage<S>,
    ) -> Result<RepositoryEnvelopeId, CommitFailure> {
        let durable = self.durable;
        let view = pending.over(staged);
        let reader = RepositoryReader::new(&view, view.content());
        let joined = if self.current == self.expected {
            self.proposed
        } else if self.force {
            return Err(CommitFailure::Stale {
                head: durable,
                message: "a forced publish must name the current head".to_string(),
            });
        } else {
            reader
                .union_envelopes(Some(self.expected), self.proposed, self.current)
                .instrument(debug_span!("publish_join"))
                .await
                .map_err(|e| join_failure(e, durable))?
        };
        if !(self.validated && self.force) {
            match validate(&reader, self.current, joined, self.force).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return Err(CommitFailure::Rejected {
                        head: durable,
                        message: format!("validation failed: {e}"),
                    });
                }
                Err(e) => return Err(CommitFailure::Internal(e)),
            }
        }
        if !self.force_labels {
            refuse_backward_labels(&reader, self.current, joined, durable).await?;
        }
        Ok(joined)
    }
}

/// The refusal of a publish whose key was used for a different one.
fn reused(head: RepositoryHead) -> CommitFailure {
    CommitFailure::Rejected {
        head,
        message: "this publish key was used for a different publish".to_string(),
    }
}

/// The answer to `key` if a publish in `keys`, whose batch `members` wait for, has it.
fn wait_in(
    keys: &[PublishKey],
    members: &mut Vec<oneshot::Sender<CommitOutcome>>,
    key: &PublishKey,
    durable: RepositoryHead,
) -> Option<Result<Accepted, CommitFailure>> {
    let first = keys.iter().find(|other| other.same_key(key))?;
    if !first.same_request(key) {
        return Some(Err(reused(durable)));
    }
    let (sender, receiver) = oneshot::channel();
    members.push(sender);
    Some(Ok(Accepted::waiting(receiver, true)))
}

/// Why `head` and a publish could not be joined.
fn join_failure(error: RepositoryUnionError, head: RepositoryHead) -> CommitFailure {
    match error {
        e @ (RepositoryUnionError::DifferentBaseView { .. }
        | RepositoryUnionError::DivergentChanges(_)
        | RepositoryUnionError::DivergentLabels(_)) => CommitFailure::Stale {
            head,
            message: format!("{e}; fetch and resolve, then publish again"),
        },
        e => CommitFailure::Internal(format!("publish: join with the current head: {e}")),
    }
}

impl CommitState {
    /// The answer to a publish sent before with `key`: from the durable head's
    /// `receipt` for it, or by waiting for the batch the first sending is in.
    fn previous(
        &mut self,
        receipt: Option<&PublishReceiptRecord>,
        durable: RepositoryHead,
        key: &PublishKey,
    ) -> Option<Result<Accepted, CommitFailure>> {
        match key.find(receipt) {
            Some(Recorded::Published(head)) => {
                return Some(Ok(Accepted {
                    answer: Answer::Published(head),
                    repeated: true,
                }));
            }
            Some(Recorded::Reused) => return Some(Err(reused(durable))),
            None => {}
        }
        if let Some(answer) = wait_in(&self.writing_keys, &mut self.writing_members, key, durable) {
            return Some(answer);
        }
        let next = self.next.as_mut()?;
        wait_in(&next.keys, &mut next.members, key, durable)
    }

    /// The accepted publications not yet durable, to read beneath a publish's stage.
    fn pending(&self) -> PendingPublications {
        let mut pending = self.writing.clone();
        if let Some(next) = &self.next {
            pending.extend(&next.publications);
        }
        pending
    }

    /// Accepts a publish whose envelope, joined onto `built_on`, is `joined`. It
    /// becomes the tentative head and joins the next batch; the receiver gets the
    /// head that batch publishes.
    fn accept(
        &mut self,
        entry: &Arc<RepositoryEntry>,
        key: PublishKey,
        built_on: RepositoryEnvelopeId,
        joined: RepositoryEnvelopeId,
        forced: bool,
        publication: Arc<StagedPublication>,
        announcement: Option<Announcement>,
        named: Option<Named>,
    ) -> oneshot::Receiver<CommitOutcome> {
        let (sender, receiver) = oneshot::channel();
        debug_assert_eq!(self.tentative.unwrap_or(built_on), built_on);
        let batch = self.next.get_or_insert_with(|| Batch {
            built_on,
            target: joined,
            forced: false,
            publications: PendingPublications::default(),
            keys: Vec::new(),
            members: Vec::new(),
            hooks: None,
            announced: Vec::new(),
            named: None,
        });
        batch.target = joined;
        batch.forced |= forced;
        batch.publications.push(publication);
        batch.keys.push(key);
        batch.members.push(sender);
        batch.announced.push(announcement.map(|announcement| {
            batch.hooks.get_or_insert(announcement.hooks);
            announcement.publish
        }));
        if let Some(named) = named {
            match &mut batch.named {
                Some(joined) => joined.join(named),
                None => batch.named = Some(named),
            }
        }
        self.tentative = Some(joined);
        if !self.committing {
            self.committing = true;
            // A thread of its own, so a publish whose client goes away does not stop
            // the batches of the others, and so the committer's writes and syncs
            // block a thread of the blocking pool rather than a runtime worker.
            let runtime = tokio::runtime::Handle::current();
            let entry = entry.clone();
            // Taken here, while the publish accepted holds its own, so a quiesce never
            // sees nothing writing between the two.
            let writing = entry.network.writers.continue_writing();
            tokio::task::spawn_blocking(move || {
                runtime.block_on(commit_batches(entry));
                drop(writing);
            });
        }
        receiver
    }
}

/// Makes batches durable, oldest first, until none is waiting.
async fn commit_batches(entry: Arc<RepositoryEntry>) {
    let mut abandoned = Abandoned(Some(entry.clone()));
    loop {
        let batch = {
            let mut state = entry.commit.state.lock().await;
            let Some(mut batch) = state.next.take() else {
                *state = CommitState::default();
                abandoned.0 = None;
                return;
            };
            state.writing = batch.publications.clone();
            state.writing_keys = batch.keys.clone();
            state.writing_members = std::mem::take(&mut batch.members);
            batch
        };
        let durable = commit_batch(&entry, &batch)
            .instrument(debug_span!("group_commit", publishes = batch.keys.len()))
            .await;
        let outcome = durable
            .as_ref()
            .map(|durable| durable.after)
            .map_err(Clone::clone);
        let mut state = entry.commit.state.lock().await;
        // Once published, the head's receipts answer a publish sent again.
        state.writing_keys.clear();
        let members = std::mem::take(&mut state.writing_members);
        if let Err(failure) = &outcome {
            // The next batch joined onto this one's head, so it fails too.
            state.writing = PendingPublications::default();
            state.tentative = None;
            if let Some(next) = state.next.take() {
                let failed = match failure.head() {
                    Some(head) => CommitFailure::Stale {
                        head,
                        message: "a publish joined before this one was not published; \
                                  publish again"
                            .to_string(),
                    },
                    None => failure.clone(),
                };
                for member in next.members {
                    let _ = member.send(Err(failed.clone()));
                }
            }
        }
        drop(state);
        for member in members {
            // A publish whose client went away no longer waits.
            let _ = member.send(outcome.clone());
        }
        if let (Ok(durable), Some(hooks)) = (durable, batch.hooks) {
            let published = announce(batch.announced, durable);
            hooks
                .published(&published)
                .instrument(debug_span!("publish_hook_published"))
                .await;
        }
    }
}

/// A batch made durable: the head it replaced, the head it published, and what each
/// of its publications added to the store, in order.
struct Durable {
    before: RepositoryHead,
    after: RepositoryHead,
    stored: Vec<StoredWrite>,
}

/// What [`PublishHooks::published`] is told about a durable batch: its announced
/// publishes.
fn announce(announced: Vec<Option<ProposedPublish>>, durable: Durable) -> PublishedBatch {
    let publishes: Vec<Published> = announced
        .into_iter()
        .zip(durable.stored)
        .filter_map(|(publish, stored)| {
            Some(Published {
                publish: publish?,
                stored,
            })
        })
        .collect();
    PublishedBatch {
        repository: publishes
            .first()
            .map(|published| published.publish.repository.clone())
            .unwrap_or_default(),
        before: durable.before,
        after: durable.after,
        publishes,
    }
}

/// Clears the commit state when the committer stops before it is done, by panicking,
/// so the publishes waiting on it fail instead of waiting forever and the next
/// publish starts a new committer.
struct Abandoned(Option<Arc<RepositoryEntry>>);

impl Drop for Abandoned {
    fn drop(&mut self) {
        let Some(entry) = self.0.take() else {
            return;
        };
        // The committer holds the lock only briefly, so it is almost always free;
        // otherwise clear the state once the unwinding releases it.
        if let Ok(mut state) = entry.commit.state.try_lock() {
            *state = CommitState::default();
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                *entry.commit.state.lock().await = CommitState::default();
            });
        }
    }
}

impl CommitFailure {
    fn head(&self) -> Option<RepositoryHead> {
        match self {
            Self::Stale { head, .. } | Self::Rejected { head, .. } | Self::Failed { head, .. } => {
                Some(*head)
            }
            Self::Internal(_) => None,
        }
    }
}

/// Stores `batch` and moves the head to it, joined with whatever another process
/// published meanwhile.
async fn commit_batch(entry: &RepositoryEntry, batch: &Batch) -> Result<Durable, CommitFailure> {
    // The objects and content in one write, then any buffered objects sealed into a
    // durable batch (e.g. a packed segment uploaded to S3) before the head can name
    // them. Sealing is a no-op for local stores.
    let stored = async {
        let stored = batch.publications.store(&*entry.network.store).await?;
        entry.network.store.seal().await?;
        Ok::<_, RepositoryStoreError>(stored)
    }
    .instrument(debug_span!("publish_store"))
    .await;
    let stored = match stored {
        Ok(stored) => stored,
        Err(e) => {
            let error = chain(&e);
            warn!(error, "publish: storing a batch failed");
            return Err(CommitFailure::Failed {
                head: read_head(entry).await?,
                message: format!("storing the published objects failed: {error}"),
            });
        }
    };

    let mut built_on = batch.built_on;
    let mut target = batch.target;
    let mut named_since = batch.named.as_ref().map(|named| named.since);
    // The head and target whose difference was last named.
    let mut checked = None;
    for _ in 0..MAX_COMMIT_ATTEMPTS {
        let head = read_head(entry).await?;
        if head.envelope != built_on {
            // Another process sharing the store moved the head, or an earlier batch
            // was joined with such a move: join again.
            if batch.forced {
                return Err(CommitFailure::Stale {
                    head,
                    message: "a forced publish must name the current head".to_string(),
                });
            }
            target = rejoin(entry, built_on, target, head)
                .instrument(debug_span!("publish_rejoin"))
                .await?;
            built_on = head.envelope;
        }
        // Last before the head moves, so what it names is stamped after any mark that
        // reads the heads too early to see this one, less the grace.
        if let (Some(since), Some(named), Some(naming)) =
            (&mut named_since, &batch.named, &entry.network.naming)
            && since.elapsed() >= naming.renew_after()
        {
            let at = tokio::time::Instant::now();
            let renamed = naming
                .named(&named.ids)
                .instrument(debug_span!("publish_rename", ids = named.ids.len()))
                .await;
            if let Err(e) = renamed {
                warn!(error = %e, "publish: naming a batch's content again failed");
                return Err(CommitFailure::Failed {
                    head,
                    message: format!("naming the published content failed: {e}; publish again"),
                });
            }
            *since = at;
        }
        if let Some(naming) = &entry.network.naming
            && checked != Some((head.envelope, target))
        {
            name_what_the_head_lacks(entry, naming.as_ref(), head, target, batch.named.as_ref())
                .instrument(debug_span!("publish_name_joined"))
                .await?;
            checked = Some((head.envelope, target));
        }
        // A validated pending view is not publication authority. After the
        // grouped store/seal (and any rejoin), check just the new structural
        // graph against the destination before allowing a head or receipt.
        let network = entry.network.clone();
        crate::blocking::drive(move || async move {
            RepositoryReader::new(&network, &network.content)
                .require_admitted_structure(head.envelope, target)
                .await
        })
        .await
        .map_err(|error| CommitFailure::Internal(error.to_string()))?
        .map_err(|error| CommitFailure::Failed {
            head,
            message: format!(
                "admitting the sealed structural objects failed: {}",
                chain(&error)
            ),
        })?;
        let new_head = head.next(target).map_err(|error| CommitFailure::Failed {
            head,
            message: format!("numbering the new head failed: {error}"),
        })?;
        let now = unix_seconds();
        let receipts: Vec<_> = batch
            .keys
            .iter()
            .map(|key| key.receipt(new_head, now))
            .collect();
        let advanced = entry
            .heads
            .advance(head, new_head, &receipts, now)
            .instrument(debug_span!("publish_cas"))
            .await;
        match advanced {
            Ok(()) => {
                return Ok(Durable {
                    before: head,
                    after: new_head,
                    stored,
                });
            }
            Err(PublicationError::Stale { .. }) => continue,
            Err(e) => {
                return Err(CommitFailure::Failed {
                    head,
                    message: format!("head advance failed: {}", chain(&e)),
                });
            }
        }
    }
    Err(CommitFailure::Stale {
        head: read_head(entry).await?,
        message: "the head kept moving under this publish; try again".to_string(),
    })
}

/// Names the content `target` requires that `head` lacks and the batch did not name,
/// with what reading it needs, just before the head moves from `head` to `target`.
///
/// A publish names what its state adds over the head it planned against, and a stage
/// what it adds over its base. Joined onto a head that dropped some of that (a forced
/// publish), the union brings it back: content no head held when a collection's mark
/// began, which no publish named, so the sweep could reclaim it under the new head.
/// Usually the difference is what the batch named, and nothing more is named.
async fn name_what_the_head_lacks(
    entry: &RepositoryEntry,
    naming: &dyn ContentNaming,
    head: RepositoryHead,
    target: RepositoryEnvelopeId,
    named: Option<&Named>,
) -> Result<(), CommitFailure> {
    let network = entry.network.clone();
    let added = crate::blocking::drive(move || async move {
        // Only read through: nothing is staged.
        let stage = RepositoryStage::new(&*network.store, 1, 1);
        let reader = RepositoryReader::new(&stage, stage.content());
        let mut required = Vec::with_capacity(2);
        for envelope in [head.envelope, target] {
            let envelope = reader.envelope(envelope).await.map_err(|e| chain(&e))?;
            let state = reader.state(envelope.state).await.map_err(|e| chain(&e))?;
            required.push(state.required_content);
        }
        ContentSetStore::new(&stage)
            .added(required[0], required[1])
            .await
            .map_err(|e| chain(&e))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|added| added)
    .map_err(|e| CommitFailure::Internal(format!("publish: compare the heads' content: {e}")))?;
    let named: HashSet<ContentId> = named
        .map(|named| named.ids.iter().copied().collect())
        .unwrap_or_default();
    let unnamed: Vec<ContentId> = added.into_iter().filter(|id| !named.contains(id)).collect();
    if unnamed.is_empty() {
        return Ok(());
    }
    let network = entry.network.clone();
    let needed =
        crate::blocking::drive(move || async move { network.content.needed_to_read(unnamed, []) })
            .await
            .map_err(|e| {
                CommitFailure::Internal(format!("publish: read what joined content needs: {e}"))
            })?;
    let failed = |message: String| CommitFailure::Failed {
        head,
        message: format!("naming the published content failed: {message}; publish again"),
    };
    let needed = needed.map_err(|e| failed(e.to_string()))?;
    naming
        .named(&needed)
        .instrument(debug_span!("publish_name", ids = needed.len()))
        .await
        .map_err(|e| {
            warn!(error = %e, "publish: naming what a join brought back failed");
            failed(e.to_string())
        })
}

/// `target`, built on `built_on`, joined with `head` and stored.
async fn rejoin(
    entry: &RepositoryEntry,
    built_on: RepositoryEnvelopeId,
    target: RepositoryEnvelopeId,
    head: RepositoryHead,
) -> Result<RepositoryEnvelopeId, CommitFailure> {
    let stage = RepositoryStage::new(
        &*entry.network.store,
        REJOIN_STAGED_OBJECTS,
        REJOIN_STAGED_BYTES,
    );
    let reader = RepositoryReader::new(&stage, stage.content());
    let joined = reader
        .union_envelopes(Some(built_on), target, head.envelope)
        .await
        .map_err(|e| join_failure(e, head))?;
    match validate(&reader, head.envelope, joined, false).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            return Err(CommitFailure::Rejected {
                head,
                message: format!("validation failed: {e}"),
            });
        }
        Err(e) => return Err(CommitFailure::Internal(e)),
    }
    let stored = async {
        stage.flush().await?;
        entry.network.store.seal().await?;
        Ok::<_, RepositoryStoreError>(())
    }
    .await;
    stored.map_err(|e| CommitFailure::Failed {
        head,
        message: format!("storing the published objects failed: {}", chain(&e)),
    })?;
    Ok(joined)
}

async fn read_head(entry: &RepositoryEntry) -> Result<RepositoryHead, CommitFailure> {
    entry
        .heads
        .head()
        .await
        .map_err(|e| CommitFailure::Internal(format!("publish: read the head: {e}")))
}

async fn read_receipt(
    entry: &RepositoryEntry,
    key: &PublishKey,
) -> Result<(RepositoryHead, Option<PublishReceiptRecord>), CommitFailure> {
    let (head, lookup) = entry
        .heads
        .head_with_receipt(key.key())
        .await
        .map_err(|e| CommitFailure::Internal(format!("publish: read the head: {e}")))?;
    Ok((head, lookup.found().copied()))
}

/// Seconds since the Unix epoch, which receipts are recorded at. A clock before the
/// epoch counts as the epoch: the receipts then expire early, never late.
pub(crate) fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Refuses a publish that moves a label from where `from` has it to a view that is not
/// forward from there; see `docs/design/wheat-label-moves.md`.
///
/// Checked when the publish is accepted only, against the head it joined onto. A
/// publish joins labels only where that head and the publish's own base agree, so the
/// labels it moves are the ones its sender moved, and the permission `force_labels`
/// gives belongs to that request alone, not to the others in its batch. A re-join in
/// [`commit_batch`] moves no label from a view other than the one checked here: a label
/// another process moved meanwhile, and this batch moved too, refuses the batch as
/// stale.
async fn refuse_backward_labels<O: ImmutableObjectStore>(
    reader: &RepositoryReader<'_, O>,
    from: RepositoryEnvelopeId,
    to: RepositoryEnvelopeId,
    head: RepositoryHead,
) -> Result<(), CommitFailure> {
    let mut budget = MergeBudget::STANDARD;
    let backward = reader
        .backward_label(from, to, &mut budget)
        .instrument(debug_span!("publish_label_check"))
        .await;
    let message = match backward {
        Ok(None) => return Ok(()),
        Ok(Some(label)) => format!(
            "label {} would move from view {} backward: {}; publish with --force-label to \
             move it anyway",
            label.name,
            label.from,
            label.not_forward.describe(&label.name, label.to)
        ),
        Err(e) => format!("checking the labels this publish moves failed: {e}"),
    };
    Err(CommitFailure::Rejected { head, message })
}

/// Checks that `to` may follow `from`: what it adds, or the whole of it when forced.
/// The outer error is a failure to read the current envelope; the inner one says why
/// `to` is invalid.
#[tracing::instrument(name = "publish_validate", level = "debug", skip_all)]
async fn validate<O: ImmutableObjectStore>(
    reader: &RepositoryReader<'_, O>,
    from: RepositoryEnvelopeId,
    to: RepositoryEnvelopeId,
    force: bool,
) -> Result<Result<(), RepositoryPublicationError>, String> {
    reader
        .envelope(from)
        .await
        .map_err(|e| format!("publish: read the current envelope: {e}"))?;
    let arrival = if force {
        Arrival::Forced
    } else {
        Arrival::Extends(from)
    };
    Ok(reader.validate_arrival(to, arrival).await)
}
