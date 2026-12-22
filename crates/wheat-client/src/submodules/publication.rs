//! A submodule install uses the workspace's exclusive materialization journal.
//! The live checkout inode identifies a rename interrupted before acknowledgement;
//! Git HEAD alone is only an observation, never a proof that the install settled.

use std::{
    ffi::OsStr,
    fs::{File, Metadata},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wheat_core::{FileKind, TreeId};
use wheat_store::{MerkleTreeStore, PublicationBarrier};

use super::{Destination, checkout_commit_in, is_empty, open_parent, publish, verify_publication};
use crate::{
    local::LocalRepository,
    materialization::{self, WorkspaceLock},
    sys,
    workspace_metadata::WorkspaceMetadata,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublicationIntent {
    path: String,
    commit: Vec<u8>,
    stage: u64,
    checkout: u64,
    parent: u64,
    empty: Option<u64>,
}

impl PublicationIntent {
    pub(crate) fn validate(&self) -> Result<()> {
        materialization::validate_path(&self.path)?;
        wheat_core::validate_git_submodule_oid(&self.commit)
            .map_err(|reason| anyhow::anyhow!("submodule journal: {reason}"))?;
        ensure!(
            self.checkout != self.stage && self.empty != Some(self.checkout),
            "invalid submodule journal directory identities"
        );
        Ok(())
    }
}

pub(super) fn stage_name(id: Uuid) -> String {
    format!(".submodule-{id}.tmp")
}

pub(super) fn install(
    workspace: &Path,
    lock: &WorkspaceLock,
    metadata: &WorkspaceMetadata,
    id: Uuid,
    path: &str,
    commit: gix::ObjectId,
    stage: &File,
    checkout: &File,
    parent: &File,
    name: &str,
    destination: &Destination,
    checkout_identity: &Metadata,
    preserve: &mut bool,
) -> Result<()> {
    // Refuse cross-volume publication before making an intent. The shared
    // stage backend syncs data; the journal barrier covers its directory links.
    let checked_volume = PublicationBarrier::new("client.submodule.stage", lock.witness())?;
    for dir in [lock.control(), stage, checkout, parent] {
        checked_volume.check_directory(dir)?;
    }
    wheat_store::sync_staged_checkout(checkout).context("sync private submodule checkout")?;
    checked_volume.sync_directory(stage)?;
    let intent = PublicationIntent {
        path: path.to_owned(),
        commit: commit.as_bytes().to_vec(),
        stage: sys::held_inode_number(stage)?,
        checkout: sys::inode_number(checkout_identity)?,
        parent: sys::inode_number(&destination.parent)?,
        empty: destination
            .empty
            .as_ref()
            .map(sys::inode_number)
            .transpose()?,
    };
    let journal = match materialization::write_submodule_intent(lock, metadata, id, intent) {
        Ok(journal) => journal,
        Err(error) => {
            // A failed post-rename barrier may already have exposed the intent.
            *preserve = materialization::journal_exists(lock.control()).unwrap_or(true);
            return Err(error);
        }
    };
    *preserve = true;
    materialization::checkpoint("submodule-intent-durable")?;
    let barrier = PublicationBarrier::new("client.submodule.install", &journal)?;
    let mut displaced = false;
    if let Err(error) = publish(
        stage,
        checkout,
        parent,
        name,
        destination.empty.as_ref(),
        &mut displaced,
    ) {
        if !displaced && super::directory_matches(stage, "checkout", checkout_identity)? {
            // No install remains live. A swap-back must itself reach a terminal
            // barrier before the recovery intent can be dropped.
            barrier.mutated();
            barrier.sync_directory(stage)?;
            barrier.sync_directory(parent)?;
            barrier.finish()?.acknowledge();
            materialization::retire_submodule_intent(lock.control(), &journal)?;
            *preserve = false;
        }
        return Err(error);
    }
    barrier.mutated();
    materialization::checkpoint("submodule-renamed")?;
    settle(
        barrier,
        workspace,
        lock,
        path,
        parent,
        stage,
        &destination.parent,
        checkout_identity,
    )?;
    materialization::retire_submodule_intent(lock.control(), &journal)?;
    *preserve = false;
    Ok(())
}

pub(crate) async fn recover_publication(
    workspace: &Path,
    lock: &WorkspaceLock,
    repository: &LocalRepository,
    tree: TreeId,
    id: Uuid,
    intent: &PublicationIntent,
    journal: File,
) -> Result<()> {
    let tracked = MerkleTreeStore::new(&repository.objects)
        .lookup_many(tree, &[&intent.path])
        .await?[0]
        .filter(|value| value.kind == FileKind::GitSubmodule)
        .context("submodule journal target is not a pinned gitlink")?;
    ensure!(
        repository.content.get_bounded(tracked.content, 32)? == intent.commit,
        "submodule journal commit is not pinned"
    );

    let control = lock.control();
    let stage_name = stage_name(id);
    let stage = sys::open_directory_at(control, &stage_name)?;
    ensure!(
        sys::held_inode_number(&stage)? == intent.stage,
        "submodule journal stage changed"
    );
    let intent_barrier = PublicationBarrier::new("client.submodule-journal.observed", &journal)?;
    intent_barrier.check_directory(&stage)?;
    intent_barrier.sync_directory(control)?;
    intent_barrier.finish()?.acknowledge();

    let (parent, name) = open_parent(lock.root(), &intent.path)?;
    let parent_identity = parent.metadata()?;
    ensure!(
        sys::inode_number(&parent_identity)? == intent.parent,
        "submodule journal parent changed"
    );
    let barrier = PublicationBarrier::new("client.submodule.install", &journal)?;
    barrier.check_directory(&stage)?;
    barrier.check_directory(&parent)?;

    let live = open_directory_if_present(&parent, name)?;
    let staged = open_directory_if_present(&stage, "checkout")?;
    let published = matches_inode(live.as_ref(), intent.checkout)?;
    let checkout = if published {
        live.as_ref().expect("matching live checkout")
    } else {
        ensure!(
            matches_inode(staged.as_ref(), intent.checkout)?,
            "pending submodule checkout changed"
        );
        match intent.empty {
            None => ensure!(
                sys::entry_kind_at(&parent, name)?.is_none(),
                "pending submodule destination changed"
            ),
            Some(old) => ensure!(
                matches_inode(live.as_ref(), old)?
                    && is_empty(live.as_ref().expect("matching old directory"))?,
                "pending submodule destination changed"
            ),
        }
        staged.as_ref().expect("matching staged checkout")
    };
    barrier.check_directory(checkout)?;
    ensure!(
        checkout_commit_in(checkout, &intent.path)?.as_deref() == Some(intent.commit.as_slice()),
        "pending submodule checkout HEAD changed"
    );
    let checkout_identity = checkout.metadata()?;
    wheat_store::sync_staged_checkout(checkout).context("resync pending submodule checkout")?;
    if published {
        // A cut immediately after the exchange can still leave the displaced
        // directory in staging. Never recursively remove a user entry.
        if sys::entry_kind_at(&stage, "checkout")?.is_some() {
            let old = intent
                .empty
                .context("unexpected displaced submodule entry")?;
            let displaced = staged
                .as_ref()
                .context("displaced submodule entry is not a directory")?;
            ensure!(
                sys::held_inode_number(displaced)? == old && is_empty(displaced)?,
                "displaced submodule directory changed; preserved in private stage"
            );
            sys::remove_directory_at(&stage, "checkout")?;
            barrier.mutated();
        }
    } else {
        let empty = live.as_ref().map(File::metadata).transpose()?;
        publish(&stage, checkout, &parent, name, empty.as_ref(), &mut false)?;
        barrier.mutated();
    }
    settle(
        barrier,
        workspace,
        lock,
        &intent.path,
        &parent,
        &stage,
        &parent_identity,
        &checkout_identity,
    )?;
    materialization::retire_submodule_intent(control, &journal)?;
    wheat_store::remove_staged_directory(control, OsStr::new(&stage_name), &stage)?;
    Ok(())
}

fn open_directory_if_present(parent: &File, name: &str) -> Result<Option<File>> {
    if sys::entry_kind_at(parent, name)? != Some(sys::EntryKind::Directory) {
        return Ok(None);
    }
    Ok(Some(sys::open_directory_at(parent, name)?))
}

fn matches_inode(file: Option<&File>, inode: u64) -> Result<bool> {
    Ok(file.map(sys::held_inode_number).transpose()? == Some(inode))
}

fn settle(
    barrier: PublicationBarrier<'_>,
    workspace: &Path,
    lock: &WorkspaceLock,
    path: &str,
    parent: &File,
    stage: &File,
    expected_parent: &Metadata,
    expected_checkout: &Metadata,
) -> Result<()> {
    barrier.sync_directory(stage)?;
    barrier.sync_directory(parent)?;
    materialization::checkpoint("submodule-before-device-barrier")?;
    let durable = barrier.finish()?;
    verify_publication(workspace, lock, path, expected_parent, expected_checkout)?;
    durable.acknowledge();
    Ok(())
}
