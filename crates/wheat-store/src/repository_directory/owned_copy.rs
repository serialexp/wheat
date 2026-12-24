//! Capability for checked locator construction in an exclusively created copy.

use std::{
    io,
    path::{Path, PathBuf},
};

use super::{PendingRepository, RepositoryDirectoryError};
use crate::{
    directory_fs::Directory,
    network_bundle::{STORAGE, STRUCTURE, create_child, verify_child},
};

/// The exact storage child created for a local, unpublished copy. The
/// borrow prevents installation while the copied locator is being rebuilt.
/// No ordinary store open or already-visible import resume can obtain it.
pub(crate) struct OwnedCopyStorage<'a> {
    pending: &'a PendingRepository,
    structure: Option<Directory>,
    storage: Directory,
    path: PathBuf,
}

impl<'a> OwnedCopyStorage<'a> {
    pub(crate) fn create(pending: &'a PendingRepository) -> Result<Self, RepositoryDirectoryError> {
        let children = CopiedStorageHandles::create(pending, false)?;
        children.bind(pending)
    }

    pub(crate) fn root(&self) -> &Directory {
        self.structure
            .as_ref()
            .unwrap_or(self.pending.stage_handle())
    }

    pub(crate) fn storage(&self) -> &Directory {
        &self.storage
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn unbind(self) -> CopiedStorageHandles {
        CopiedStorageHandles {
            structure: self.structure,
            storage: self.storage,
            path: self.path,
        }
    }

    pub(crate) fn verify(&self) -> io::Result<()> {
        let stage = self.pending.lock.parent();
        if self.pending.installed
            || !stage.matches(&self.pending.stage_name, self.pending.stage_handle())?
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "copied stage is no longer unpublished and held",
            ));
        }
        self.pending
            .verified_directory()
            .map_err(io::Error::other)?;
        if let Some(structure) = &self.structure {
            verify_child(self.pending.stage_handle(), STRUCTURE, structure)?;
        }
        verify_child(self.root(), STORAGE, &self.storage)
    }
}

/// Owned handles let a two-phase wire export retain the exclusively created
/// storage across its public StructureExport value. Binding verifies them
/// against the same still-unpublished parent at finish time.
#[derive(Debug)]
pub(crate) struct CopiedStorageHandles {
    structure: Option<Directory>,
    storage: Directory,
    path: PathBuf,
}

impl CopiedStorageHandles {
    pub(crate) fn create_export(
        pending: &PendingRepository,
    ) -> Result<Self, RepositoryDirectoryError> {
        Self::create(pending, true)
    }

    fn create(
        pending: &PendingRepository,
        exporting: bool,
    ) -> Result<Self, RepositoryDirectoryError> {
        if pending.installed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "copy stage has already been installed",
            )
            .into());
        }
        let mut path = pending.verified_directory()?.root().to_path_buf();
        let structure = if exporting {
            path.push(STRUCTURE);
            Some(create_child(pending.stage_handle(), STRUCTURE)?)
        } else {
            None
        };
        let storage = create_child(
            structure.as_ref().unwrap_or(pending.stage_handle()),
            STORAGE,
        )?;
        path.push(STORAGE);
        Ok(Self {
            structure,
            storage,
            path,
        })
    }

    pub(crate) fn export_root(&self) -> &Directory {
        self.structure
            .as_ref()
            .expect("export creates a held structure directory")
    }

    pub(crate) fn storage(&self) -> &Directory {
        &self.storage
    }

    pub(crate) fn bind(
        self,
        pending: &PendingRepository,
    ) -> Result<OwnedCopyStorage<'_>, RepositoryDirectoryError> {
        let stage = OwnedCopyStorage {
            pending,
            structure: self.structure,
            storage: self.storage,
            path: self.path,
        };
        stage.verify()?;
        Ok(stage)
    }
}
