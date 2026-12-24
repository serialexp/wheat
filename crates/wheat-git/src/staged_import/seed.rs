//! Inheriting completed mappings from another import of the same history.
//!
//! A fork's import starts from its upstream's: the commits they share keep the exact
//! mappings the upstream import made, and only the fork's own commits are staged.
//! Seeded mappings are taken as they are, whatever LFS policy made them, so the fork
//! names the shared history exactly as the upstream does even when it expands Git
//! LFS pointers differently.

use std::path::Path;

use wheat_store::{ContentStore, ImmutableObjectStore, PersistedCommitWriter};

use super::{
    CACHE_BYTES, CACHE_ENTRIES, PROOF_RECEIPTS, ProofReceipts, ProofWork, StageImportOptions,
    StagedImportError, cache, git_error_local, hex, pinned_refs, snapshot_bytes,
    verify_mapping_objects,
};
use crate::journal::{ImportJournal, NativeResult};

/// Opens (or creates) the journal of `git_path`'s import with `options`, bound to the
/// repository's current refs and to the options' LFS policy, as [`super::stage_import`]
/// would: for seeding it before the first stage. The caller owns its lifetime;
/// use [`ImportJournal::close`] after the last batch to check SQLite shutdown.
pub fn open_journal(
    git_path: impl AsRef<Path>,
    journal_path: impl AsRef<Path>,
    options: &StageImportOptions<'_>,
) -> Result<ImportJournal, StagedImportError> {
    let git_path = git_path.as_ref();
    let git = gix::open(git_path).map_err(git_error_local)?;
    let pinned = pinned_refs(&git, options.limits.max_refs)?;
    let snapshot = snapshot_bytes(&git, git_path, &pinned)?;
    let journal = ImportJournal::open(journal_path, &snapshot)?;
    journal.bind_lfs_policy(options.lfs_policy())?;
    Ok(journal)
}

/// What one [`ImportJournal::seed_completed`] call did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SeedSummary {
    /// Mappings newly seeded; one seeded before is not counted again.
    pub seeded: usize,
    /// Seeded mappings of the whole journal still waiting for their first parent.
    pub unfinished: usize,
}

impl ImportJournal {
    /// Seeds completed mappings, `(Git commit ID, mapping)`, that another import of the
    /// same history made, so [`super::stage_import`] takes them as done.
    ///
    /// Each commit must be in the Git repository at `git_path`, whose ordered parents it
    /// is recorded with. Its mapping is authenticated against `objects` before it is
    /// taken: its change is the commit's import identity, its revision, application and
    /// view exist and relate as the importer writes them, its revision's provenance names
    /// the commit and its ordered parents, and its application builds on its first
    /// parent's seeded view (the empty view for a root). A missing object or any mismatch
    /// fails the call and nothing of it is kept. A durability error from COMMIT
    /// is ambiguous; a fresh checked open recovers the intact journal.
    ///
    /// Mappings may come in any order and across calls, as [`ImportJournal::completed`]
    /// pages them; a mapping whose first parent has not been seeded yet waits for it,
    /// and staging is refused while any wait ([`SeedSummary::unfinished`]). Seeding the
    /// same mapping again is a no-op; a different one for a seeded commit is refused.
    ///
    /// Trees and edits are not replayed here: staging replays each seeded commit it
    /// builds on, and finalization validates the whole repository state.
    pub async fn seed_completed<O: ImmutableObjectStore>(
        &mut self,
        git_path: impl AsRef<Path>,
        objects: &O,
        content: &ContentStore,
        mappings: &[(Vec<u8>, NativeResult)],
    ) -> Result<SeedSummary, StagedImportError> {
        let git = gix::open(git_path.as_ref()).map_err(git_error_local)?;
        let empty = PersistedCommitWriter::new(objects, content)
            .empty_view()
            .await?;
        let cached = cache::CachedObjects::new(objects, CACHE_ENTRIES, CACHE_BYTES);
        let mut receipts = ProofReceipts::new(PROOF_RECEIPTS);
        let mut work = ProofWork::default();
        let seeding = self.begin_seeding()?;
        let mut seeded = 0;
        for (oid, mapping) in mappings {
            let commit_id = gix::ObjectId::try_from(oid.as_slice()).map_err(|_| {
                StagedImportError::InvalidMapping(hex(oid), "not a Git commit ID".into())
            })?;
            let commit = git.find_commit(commit_id).map_err(git_error_local)?;
            let parents = commit
                .parent_ids()
                .map(|parent| parent.as_bytes().to_vec())
                .collect::<Vec<_>>();
            seeding.add_pending(oid, &parents)?;
            if seeding.result(oid)? == Some(*mapping) {
                continue;
            }
            let expected_target = match parents.first() {
                None => Some(empty),
                Some(parent) => seeding.result(parent)?.map(|parent| parent.view_id),
            };
            let target = verify_mapping_objects(
                &cached,
                wheat_store::CommitContentSource::checked(content),
                oid,
                *mapping,
                &parents,
                expected_target,
                false,
                &mut receipts,
                &mut work,
            )
            .await?;
            seeding.complete(oid, *mapping, target)?;
            seeded += 1;
        }
        seeding.commit()?;
        Ok(SeedSummary {
            seeded,
            unfinished: self.unfinished_seeds()?,
        })
    }
}
