//! Recovery authority for the next, unrecorded staging batch only.
//!
//! Callers supply a slot from the authenticated batcher prefix, never a name
//! found by listing the transaction. A recorded slot can contain displaced
//! workspace data and must not use this recovery path.

use std::{fs::File, io::Read};

use anyhow::{Result, ensure};
use wheat_core::{ContentId, FileKind};
use wheat_store::PublicationBarrier;

use crate::{sys, workspace_files::RawPreimage};

use super::batch::Volume;

pub(super) fn check_transaction(volume: Volume, tx: &File) -> Result<()> {
    volume.check_directory(tx)?;
    ensure!(
        sys::is_private_probe_directory(tx)?,
        "materialization transaction directory is not private"
    );
    Ok(())
}

/// A reusable name buffer, not an allocation for each leaf in the hot path.
pub(super) fn writing_name<'a>(scratch: &'a mut String, staged: &str) -> &'a str {
    scratch.clear();
    scratch.push_str("writing-");
    scratch.push_str(staged);
    scratch
}

pub(super) struct PrivateSlot<'a> {
    tx: &'a File,
    name: &'a str,
    entry: sys::EntryIdentity,
}

impl<'a> PrivateSlot<'a> {
    pub(super) fn inspect(
        volume: Volume,
        tx: &'a File,
        name: &'a str,
        kind: FileKind,
    ) -> Result<Option<Self>> {
        let Some(entry) = sys::named_entry_identity(tx, name)? else {
            return Ok(None);
        };
        volume.check_device(entry.id)?;
        let expected_kind = match kind {
            FileKind::Regular | FileKind::Executable => sys::EntryKind::Regular,
            FileKind::Symlink => sys::EntryKind::Symlink,
            FileKind::GitSubmodule => anyhow::bail!("submodule cannot have a staged leaf"),
        };
        ensure!(
            entry.kind == expected_kind && entry.single_link && entry.owned,
            "refusing unexpected type, owner or link count for private staging slot {name:?}"
        );
        Ok(Some(Self { tx, name, entry }))
    }

    fn check_named(&self) -> Result<()> {
        ensure!(
            sys::named_entry_identity(self.tx, self.name)? == Some(self.entry),
            "private staging slot {:?} changed identity or type",
            self.name
        );
        Ok(())
    }

    /// Hash through, and sync, the very same regular descriptor. A `false`
    /// result is only a byte/kind mismatch, never an ambiguous I/O result.
    pub(super) fn authenticate_and_sync(
        &self,
        volume: Volume,
        expected: &RawPreimage,
        barrier: &PublicationBarrier<'_>,
        scratch: &mut [u8],
    ) -> Result<bool> {
        if self.entry.kind == sys::EntryKind::Symlink {
            let scratch = &mut scratch[..4_096];
            let length = sys::read_symlink_at(self.tx, self.name, scratch)?;
            self.check_named()?;
            return Ok(length as u64 == expected.length
                && super::raw_preimage(FileKind::Symlink, &scratch[..length]) == *expected);
        }
        let mut file = sys::open_file_at(self.tx, self.name, sys::OpenFile::READ)?;
        volume.check_mount(&file)?;
        ensure!(
            sys::held_entry_identity(&file)? == self.entry,
            "private staging slot {:?} was replaced before open",
            self.name
        );
        let kind = if self.entry.executable {
            FileKind::Executable
        } else {
            FileKind::Regular
        };
        let mut matches = kind == expected.kind && sys::fd_length(&file)? == expected.length;
        if matches {
            let mut hash = ContentId::hasher();
            let mut remaining = expected.length;
            loop {
                let read = file.read(scratch)?;
                if read == 0 || read as u64 > remaining {
                    matches = read == 0
                        && remaining == 0
                        && *hash.finalize().as_bytes() == expected.digest;
                    break;
                }
                remaining -= read as u64;
                hash.update(&scratch[..read]);
            }
        }
        self.check_named()?;
        if matches {
            super::checkpoint("before-adopted-leaf-sync")?;
            barrier.sync_regular_file(&file)?;
            super::checkpoint("adopted-leaf-synced")?;
            self.check_named()?;
        }
        Ok(matches)
    }

    pub(super) fn discard(self, volume: Volume) -> Result<()> {
        // Do not follow a symlink at the slot, nor ignore disappearance/rebind.
        // The private directory is exclusively held by the cooperative lock.
        check_transaction(volume, self.tx)?;
        self.check_named()?;
        sys::remove_file_at(self.tx, self.name)?;
        Ok(())
    }
}
