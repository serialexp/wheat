//! Positive ownership of a fresh packed namespace. An ordinary open cannot
//! produce this proof from absent files, even under an empty directory.

#[cfg(target_os = "macos")]
use std::path::Path;
use std::{ffi::OsStr, io};

use crate::PrivateDirectory;

pub(super) const PACKED: &str = "packed";

/// The storage root comes from an exclusive mkdir, not an ordinary open.
pub(super) struct FreshStore<'a> {
    parent: &'a PrivateDirectory,
    root_name: &'a OsStr,
    pub(super) root: PrivateDirectory,
}

impl<'a> FreshStore<'a> {
    pub(super) fn create(parent: &'a PrivateDirectory, root_name: &'a OsStr) -> io::Result<Self> {
        let root = parent.create_directory(root_name)?;
        Ok(Self {
            parent,
            root_name,
            root,
        })
    }

    pub(super) fn create_packed(&self) -> io::Result<PrivateDirectory> {
        self.parent.verify_child(self.root_name, &self.root)?;
        self.root.create_directory(OsStr::new(PACKED))
    }

    pub(super) fn verify_links(&self, packed: &PrivateDirectory) -> io::Result<()> {
        self.parent.verify_child(self.root_name, &self.root)?;
        self.root.verify_child(OsStr::new(PACKED), packed)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn verify(&self, packed: &PrivateDirectory, path: &Path) -> io::Result<()> {
        self.verify_links(packed)?;
        packed.verify_path(path)?;
        let device = packed.held().device()?;
        if self.root.held().device()? != device || self.parent.held().device()? != device {
            return Err(io::ErrorKind::CrossesDevices.into());
        }
        // Reject every sibling of just-created packed. This sees aliases,
        // broken links and partial generations without traversing them.
        self.root.names(|name, is_directory, _| {
            if name == OsStr::new(PACKED) && is_directory {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "fresh storage has other entries",
                ))
            }
        })
    }
}
