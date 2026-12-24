//! Re-pinning a staged import to its source's moved refs.
//!
//! A journal is bound to the refs it was pinned to, and [`super::stage_import`]
//! refuses it once they move. A rollover re-pins it instead: it keeps every mapping a
//! new ref still reaches, adds the commits the new refs reach that the journal lacks,
//! and prunes the rest. A fast-forward stages only the new commits; a force-push drops
//! the commits it left behind and keeps the ancestors both sides share; a deleted ref's
//! own commits go. The whole rollover is one journal transaction, which binds the new
//! refs last. A failure before commit leaves the old refs; an ambiguous commit or
//! close reports an error and a checked open recovers the intact old or new state.

use std::path::Path;

use wheat_core::ObjectId;
use wheat_store::ImmutableObjectStore;

use super::{
    DISCOVERY_BATCH, StageImportOptions, StagedImportError, git_error_local, hex, import_change_id,
    pinned_refs, snapshot_bytes,
};
use crate::journal::{ImportJournal, JournalRollover};

/// The deepest a rollover follows one commit's ancestry before asking the journal
/// again what is still missing, so a long new history is discovered in few rounds
/// while the stack stays bounded.
const MAX_DISCOVERY_STACK: usize = 4096;
/// Completed mappings authenticated per page.
const AUTHENTICATION_PAGE: usize = 256;

/// What [`stage_import_rollover`] did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StageRolloverResult {
    /// The refs had not moved: the journal was left as it was.
    pub unchanged: bool,
    /// Commits the new refs reach that the journal did not hold, now pending.
    pub discovered: usize,
    /// Commits no ref reaches any more, pending or completed, now gone.
    pub pruned: usize,
    /// Completed mappings a ref still reaches, each authenticated and kept.
    pub retained_completed: usize,
}

/// Re-pins the staged import at `journal_path` to the refs `git_path` has now.
///
/// Every completed mapping a ref still reaches is authenticated before it is kept: its
/// change is the commit's import identity, the commit is in Git with the ordered parents
/// the journal recorded, and its revision, view and application are all in `objects`.
/// Before commit, failure leaves the journal unchanged. Refs that have not moved need no rollover,
/// so a rollover repeated is a no-op. `options` must be those the import is staged with:
/// they bound the refs, and the journal refuses another LFS policy.
///
/// Afterwards [`super::stage_import`] stages what the rollover discovered.
pub async fn stage_import_rollover<O: ImmutableObjectStore>(
    git_path: impl AsRef<Path>,
    journal_path: impl AsRef<Path>,
    objects: &O,
    options: &StageImportOptions<'_>,
) -> Result<StageRolloverResult, StagedImportError> {
    let git_path = git_path.as_ref();
    let git = gix::open(git_path).map_err(git_error_local)?;
    let pinned = pinned_refs(&git, options.limits.max_refs)?;
    let snapshot = snapshot_bytes(&git, git_path, &pinned)?;
    let (mut journal, bound) = ImportJournal::open_for_rollover(journal_path, &snapshot)?;
    journal.bind_lfs_policy(options.lfs_policy())?;
    if bound == snapshot {
        journal.close()?;
        return Ok(StageRolloverResult {
            unchanged: true,
            ..StageRolloverResult::default()
        });
    }

    let rollover = journal.begin_rollover()?;
    let mut discovered = 0;
    for tip in pinned.values() {
        if rollover.add_tip(tip.as_bytes(), &commit_parents(&git, *tip)?)? {
            discovered += 1;
        }
    }
    loop {
        let missing = rollover.missing_reachable(DISCOVERY_BATCH)?;
        if missing.is_empty() {
            break;
        }
        for oid in missing {
            discovered += discover_ancestry(&git, &rollover, oid)?;
        }
    }
    rollover.mark_reachable()?;
    let retained_completed = authenticate_reachable(&git, &rollover, objects).await?;
    let summary = rollover.finish(&snapshot)?;
    journal.close()?;
    Ok(StageRolloverResult {
        unchanged: false,
        discovered,
        pruned: summary.pruned,
        retained_completed,
    })
}

/// Adds `oid` and the ancestors it reaches that the journal lacks, depth first, up to
/// [`MAX_DISCOVERY_STACK`] at once; returns how many were new.
fn discover_ancestry(
    git: &gix::Repository,
    rollover: &JournalRollover<'_>,
    oid: Vec<u8>,
) -> Result<usize, StagedImportError> {
    let mut added = 0;
    let mut stack = vec![oid];
    while let Some(oid) = stack.pop() {
        if rollover.contains(&oid)? {
            continue;
        }
        let id = commit_id(&oid)?;
        let parents = commit_parents(git, id)?;
        rollover.add_pending(&oid, &parents)?;
        added += 1;
        for parent in parents {
            // Past the bound, the next round of `missing_reachable` finds it.
            if stack.len() < MAX_DISCOVERY_STACK && !rollover.contains(&parent)? {
                stack.push(parent);
            }
        }
    }
    Ok(added)
}

/// Authenticates every completed mapping a new ref reaches; returns how many.
async fn authenticate_reachable<O: ImmutableObjectStore>(
    git: &gix::Repository,
    rollover: &JournalRollover<'_>,
    objects: &O,
) -> Result<usize, StagedImportError> {
    let mut authenticated = 0;
    let mut after = None::<Vec<u8>>;
    let mut ids = Vec::with_capacity(AUTHENTICATION_PAGE * 3);
    loop {
        let page = rollover.reachable_completed(after.as_deref(), AUTHENTICATION_PAGE)?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = Some(last.clone());
        ids.clear();
        for (oid, mapping) in &page {
            let bad = |why: &str| StagedImportError::InvalidMapping(hex(oid), why.to_owned());
            if mapping.change_id != import_change_id(oid) {
                return Err(bad("change identity"));
            }
            let git_parents = commit_parents(git, commit_id(oid)?)?;
            if git_parents != rollover.parents(oid)? {
                return Err(bad("journal parents differ from the Git commit's"));
            }
            ids.extend([
                ObjectId::from(mapping.revision_id),
                ObjectId::from(mapping.view_id),
                ObjectId::from(mapping.application_id),
            ]);
        }
        let present = objects.exists_many(&ids).await?;
        if let Some(missing) = present.iter().position(|present| !present) {
            let (oid, _) = &page[missing / 3];
            return Err(StagedImportError::InvalidMapping(
                hex(oid),
                format!("object {} is not in the store", ids[missing]),
            ));
        }
        authenticated += page.len();
    }
    Ok(authenticated)
}

fn commit_id(oid: &[u8]) -> Result<gix::ObjectId, StagedImportError> {
    gix::ObjectId::try_from(oid)
        .map_err(|_| StagedImportError::Git(format!("{} is not a Git commit ID", hex(oid))))
}

fn commit_parents(
    git: &gix::Repository,
    oid: gix::ObjectId,
) -> Result<Vec<Vec<u8>>, StagedImportError> {
    Ok(git
        .find_commit(oid)
        .map_err(git_error_local)?
        .parent_ids()
        .map(|parent| parent.as_bytes().to_vec())
        .collect())
}
