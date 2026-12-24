//! The terminal durability boundary for a publication on one filesystem.

use std::{fs::File, io};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::directory_fs::Directory;
use crate::{directory_fs::PrivateDirectory, durability::sync_directory_handle};

/// Orders directory syncs before a terminal, same-volume regular-file barrier.
///
/// Create this before a namespace mutation so unsupported mount layouts can
/// be rejected before making changes. Callers use one barrier per independently
/// changed volume and must only acknowledge or settle the publication after
/// all barriers finish. For a rename across parents on the same volume, sync
/// both parents. A directory flush alone is insufficient on Darwin.
#[must_use = "finish every successful publication before acknowledging it"]
pub struct PublicationBarrier<'a> {
    witness: Witness<'a>,
    site: &'static str,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    device: u64,
    trace: crate::publication_record::BarrierTrace,
}

enum Witness<'a> {
    Borrowed(&'a File),
    Owned(File),
}

impl Witness<'_> {
    fn file(&self) -> &File {
        match self {
            Self::Borrowed(file) => file,
            Self::Owned(file) => file,
        }
    }
}

impl PublicationBarrier<'static> {
    pub(crate) fn with_owned_witness(site: &'static str, file: File) -> io::Result<Self> {
        Self::from_witness(site, Witness::Owned(file))
    }
}

impl<'a> PublicationBarrier<'a> {
    pub fn new(site: &'static str, witness: &'a File) -> io::Result<Self> {
        Self::from_witness(site, Witness::Borrowed(witness))
    }

    fn from_witness(site: &'static str, witness: Witness<'a>) -> io::Result<Self> {
        let metadata = witness.file().metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "publication witness is not a regular file",
            ));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let (device, inode) = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let (device, inode) = (0, 0);
        Ok(Self {
            witness,
            site,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            device,
            trace: crate::publication_record::BarrierTrace::new(site, device, inode),
        })
    }

    pub fn check_directory(&self, directory: &File) -> io::Result<()> {
        self.inspect_directory(directory).map(|_| ())
    }

    fn inspect_directory(&self, directory: &File) -> io::Result<std::fs::Metadata> {
        let metadata = directory.metadata()?;
        if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "publication parent is not a directory",
            ));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::fs::MetadataExt;
            if self.device != metadata.dev() {
                return Err(io::Error::new(io::ErrorKind::CrossesDevices, self.site));
            }
        }
        Ok(metadata)
    }

    /// Mark a successful namespace or file mutation completed by the caller.
    /// A recorder pairs it with this capability's later directory and flush
    /// events. No audit work happens in ordinary builds.
    pub fn mutated(&self) {
        self.trace.record("mutation", None);
    }

    /// Mark a durable change to data in a file whose name did not change.
    pub fn file_data_changed(&self) {
        self.trace.record("file-mutation", None);
    }

    /// Submit a held regular file's data without draining the device cache.
    /// Finish the volume barrier separately, once all batch data and names
    /// have been submitted. Do not call on a symlink or a different volume.
    pub fn sync_regular_file(&self, file: &File) -> io::Result<()> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "publication input is not a regular file",
            ));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::fs::MetadataExt;
            if self.device != metadata.dev() {
                return Err(io::Error::new(io::ErrorKind::CrossesDevices, self.site));
            }
        }
        crate::publication_fault::before("durability.file-sync")?;
        #[cfg(target_os = "macos")]
        crate::durability::fsync(file)?;
        #[cfg(not(target_os = "macos"))]
        file.sync_all()?;
        self.trace.record("file-synced", Some(&metadata));
        Ok(())
    }

    pub(crate) fn sync_witness_file(&self) -> io::Result<()> {
        self.sync_regular_file(self.witness.file())
    }

    pub fn sync_directory(&self, directory: &File) -> io::Result<()> {
        let metadata = self.inspect_directory(directory)?;
        sync_directory_handle(directory)?;
        self.trace.directory_synced(&metadata);
        Ok(())
    }

    pub fn check_private_directory(&self, directory: &PrivateDirectory) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return self.check_store_directory(directory.held());
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = directory;
            Ok(())
        }
    }

    pub fn sync_private_directory(&self, directory: &PrivateDirectory) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return self.sync_store_directory(directory.held());
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        directory.sync()
    }

    /// Sync a held directory and its reachable ancestors on this volume.
    /// Used at first publication, when an existing enclosing link may be the
    /// visible result of a failed setup operation rather than durable state.
    ///
    /// Not durable on Windows: there this and [`Self::sync_private_ancestors`] skip
    /// the ancestors. That Wheat compiles for Windows says nothing about it; see
    /// "Windows stores are not durable" in `TODO.md`.
    pub fn sync_held_ancestors(&self, directory: &File) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return self.sync_store_ancestors(&Directory(directory.try_clone()?));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        self.sync_directory(directory)
    }

    pub fn sync_private_ancestors(&self, directory: &PrivateDirectory) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return self.sync_store_ancestors(directory.held());
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        directory.sync()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn sync_store_ancestors(&self, directory: &Directory) -> io::Result<()> {
        directory.visit_ancestors(true, |directory| self.sync_directory(directory))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn check_store_directory(&self, directory: &Directory) -> io::Result<()> {
        self.check_directory(directory.file())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn sync_store_directory(&self, directory: &Directory) -> io::Result<()> {
        self.sync_directory(directory.file())
    }

    /// Completes this durable boundary. On Linux, the preceding file and
    /// directory syncs already cover it, so this adds no kernel call.
    pub fn finish(self) -> io::Result<DurablePublication> {
        self.complete(false)
    }

    /// Finish a boundary whose witness also contains new progress bytes.
    /// On Darwin the full sync submits that inode's data and drains the
    /// device queue. On Linux explicitly sync its data; directory fsyncs
    /// alone cannot persist appended bytes.
    pub fn finish_progress(self) -> io::Result<DurablePublication> {
        self.complete(true)
    }

    fn complete(self, sync_progress: bool) -> io::Result<DurablePublication> {
        self.trace.record("device-barrier-start", None);
        crate::publication_fault::before_named_barrier(self.site)?;
        #[cfg(not(target_os = "macos"))]
        if sync_progress {
            self.witness.file().sync_data()?;
        }
        #[cfg(target_os = "macos")]
        let _ = sync_progress;
        self.flush()?;
        self.trace.finished();
        Ok(DurablePublication { trace: self.trace })
    }

    fn flush(&self) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            crate::durability::full_sync(self.witness.file())?;
            self.trace.record("F_FULLFSYNC", None);
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = self.witness;
            crate::publication_fault::before("durability.device-flush")
        }
    }
}

/// Evidence that the barrier completed; callers mark the actual acknowledgement
/// or settlement after any additional fallible work it requires.
pub struct DurablePublication {
    trace: crate::publication_record::BarrierTrace,
}

impl DurablePublication {
    pub fn acknowledge(self) {
        self.trace.record("acknowledgement", None);
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::publication_fault::{capture, capture_many};

    const DIR_SYNC: &str = if cfg!(target_os = "macos") {
        "durability.fsync"
    } else {
        "durability.directory-sync"
    };
    const FULL_SYNC: &str = "durability.device-flush";

    #[test]
    fn publication_barrier_orders_directory_syncs_and_checks_returned_errors() {
        let root = tempfile::tempdir().unwrap();
        let parent = File::open(root.path()).unwrap();
        let child = tempfile::tempdir_in(root.path()).unwrap();
        let sibling = File::open(child.path()).unwrap();
        let witness = tempfile::tempfile_in(root.path()).unwrap();
        let operation = || {
            let barrier = PublicationBarrier::new("test.two-directories", &witness)?;
            barrier.mutated();
            barrier.sync_directory(&parent)?;
            barrier.sync_directory(&sibling)?;
            barrier.finish()?.acknowledge();
            Ok::<_, io::Error>(())
        };
        let (result, expected) = capture(None, operation);
        result.unwrap();
        assert_eq!(expected, [DIR_SYNC, DIR_SYNC, FULL_SYNC]);
        for cut in 0..expected.len() {
            let (result, seen) = capture(Some(cut), operation);
            assert!(result.is_err());
            assert_eq!(seen, expected[..=cut]);
        }
        let ((first, retry), seen) = capture_many(&[1, 4], || (operation(), operation()));
        assert!(first.is_err() && retry.is_err());
        assert_eq!(seen, [DIR_SYNC, DIR_SYNC, DIR_SYNC, DIR_SYNC, FULL_SYNC]);
        operation().unwrap();
    }

    #[test]
    fn publication_barrier_submits_regular_leaf_without_an_extra_device_flush() {
        use std::io::Write;
        let root = tempfile::tempdir().unwrap();
        let parent = File::open(root.path()).unwrap();
        let witness = tempfile::tempfile_in(root.path()).unwrap();
        let mut leaf = tempfile::tempfile_in(root.path()).unwrap();
        leaf.write_all(b"one newly dirty staged leaf").unwrap();
        let barrier = PublicationBarrier::new("test.staged-leaf", &witness).unwrap();
        assert_eq!(
            barrier.sync_regular_file(&parent).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let (result, sites) = capture(None, || {
            barrier.sync_regular_file(&leaf)?;
            barrier.sync_directory(&parent)?;
            barrier.finish_progress()?.acknowledge();
            Ok::<_, io::Error>(())
        });
        result.unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(
            sites,
            ["durability.file-sync", DIR_SYNC, DIR_SYNC, FULL_SYNC]
        );
        #[cfg(target_os = "linux")]
        assert_eq!(sites, ["durability.file-sync", DIR_SYNC, FULL_SYNC]);
    }

    #[test]
    fn publication_barrier_refuses_a_nonregular_witness_and_other_volume() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let parent = File::open(root.path()).unwrap();
        let error = PublicationBarrier::new("test.bad-witness", &parent)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        let other = std::env::var_os("WHEAT_TEST_OTHER_VOLUME");
        #[cfg(target_os = "linux")]
        let other = other.or_else(|| Some("/dev/shm".into()));
        let Some(other) = other else { return };
        let witness = tempfile::tempfile_in(root.path()).unwrap();
        let foreign = File::open(other).unwrap();
        assert_ne!(
            witness.metadata().unwrap().dev(),
            foreign.metadata().unwrap().dev()
        );
        let barrier = PublicationBarrier::new("test.foreign-volume", &witness).unwrap();
        let (result, seen) = capture(None, || barrier.sync_directory(&foreign));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::CrossesDevices);
        assert!(seen.is_empty(), "reject before any directory sync");
    }
}
