//! Whether everything in a packed store reached media.
//!
//! A deferred writer syncs nothing, and leaves files that look exactly like a
//! durable writer's. So it first records in the store itself that its contents are
//! provisional, and that record outlives the writer. Only two things remove it:
//! syncing the whole closed stage, or a durable open that syncs the whole store.
//!
//! The record is never synced. After a power loss a store holds only what did
//! reach media, whether or not the record is among it; a record that comes back
//! costs one more sync.

use std::{ffi::OsStr, fs::File, io};

use super::{catalog::CATALOG_LOCK_FILE, creation::PACKED};
use crate::{
    Durability,
    directory_fs::{Directory, PrivateDirectory},
};

/// In the catalog's directory while the store holds unsynced files.
pub(super) const PROVISIONAL_FILE: &str = "catalog.provisional";

const STORAGE: &str = "storage";

/// Evidence that what a packed store held when it was opened is on media, and that
/// its writer syncs whatever it adds. Admission and qualification require it, and
/// nothing outside this module can make one.
#[derive(Clone, Copy, Debug)]
pub(super) struct SettledRoot(());

impl SettledRoot {
    /// Marks or settles an existing store as it is opened. Call under the catalog
    /// lock, before anything in the store is read or written. `storage` is the
    /// whole store, of which `packed` is the catalog's directory.
    pub(super) fn open(
        storage: &PrivateDirectory,
        packed: &PrivateDirectory,
        durability: Durability,
    ) -> io::Result<Option<Self>> {
        if durability == Durability::Deferred {
            mark_provisional(packed)?;
            return Ok(None);
        }
        let marker = OsStr::new(PROVISIONAL_FILE);
        if packed.regular_file_len(marker)?.is_some() {
            // A deferred writer may have created the store's own path too.
            storage.sync_ancestors()?;
            storage.sync_tree()?;
            packed.unlink(marker)?;
        }
        Ok(Some(Self(())))
    }

    /// A store this call's caller just created holds nothing unsynced.
    pub(super) fn create(durability: Durability) -> Option<Self> {
        (durability == Durability::Durable).then_some(Self(()))
    }
}

/// Records, before the first unsynced write, that the store in `packed` is provisional.
pub(super) fn mark_provisional(packed: &PrivateDirectory) -> io::Result<()> {
    let marker = OsStr::new(PROVISIONAL_FILE);
    if packed.regular_file_len(marker)?.is_none() {
        packed.create_file(marker)?;
    }
    Ok(())
}

/// The closed provisional store of a private stage, held against writers until the
/// stage is synced.
pub(crate) struct ProvisionalStage {
    packed: Directory,
    _lock: File,
}

impl ProvisionalStage {
    /// The provisional store in `stage`, if it has one. Fails while it is open.
    pub(crate) fn hold(stage: &Directory) -> io::Result<Option<Self>> {
        let packed = stage
            .child(OsStr::new(STORAGE))
            .and_then(|storage| storage.child(OsStr::new(PACKED)));
        let packed = match packed {
            Ok(packed) => packed,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !packed.contains(OsStr::new(PROVISIONAL_FILE))? {
            return Ok(None);
        }
        let lock = packed.lock_file(OsStr::new(CATALOG_LOCK_FILE))?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::ResourceBusy,
                "a staged packed store is still open",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        Ok(Some(Self {
            packed,
            _lock: lock,
        }))
    }

    /// Call once the whole stage is synced.
    pub(crate) fn settled(self) -> io::Result<()> {
        self.packed.unlink(OsStr::new(PROVISIONAL_FILE))
    }
}
