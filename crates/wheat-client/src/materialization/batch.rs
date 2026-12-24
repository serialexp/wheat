//! Held-volume checks and the shared descriptor allowance for checkout phases.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io,
};

use anyhow::{Context, Result, ensure};
use wheat_store::PublicationBarrier;

use crate::sys::{self, FileIdentity};

use super::{STAGING_WORKERS, checkpoint, mkdirat_new, open_dir_at_optional};

pub(super) const STAGE_SEAL: &str = "client.materialization.stage-seal";
pub(super) const INSTALL_SEAL: &str = "client.materialization.install-seal";
pub(super) const PROGRESS_APPEND: &str = "client.materialization.progress-append";
pub(super) const PROGRESS_RESYNC: &str = "client.materialization.progress-resync";

#[derive(Clone, Copy)]
pub(super) struct Volume {
    mount: u64,
    pub(super) device: u64,
}

impl Volume {
    pub(super) fn new(root: &File) -> Result<Self> {
        Ok(Self {
            mount: sys::workspace_mount(root)?,
            device: sys::directory_identity(root)?.0,
        })
    }

    pub(super) fn check_mount(self, file: &File) -> Result<()> {
        if sys::workspace_mount(file)? != self.mount {
            return Err(io::Error::new(
                io::ErrorKind::CrossesDevices,
                "materialization crossed the held workspace mount",
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn check_directory(self, directory: &File) -> Result<FileIdentity> {
        self.check_mount(directory)?;
        let id = sys::directory_identity(directory)?;
        self.check_device(id)?;
        Ok(id)
    }

    pub(super) fn check_device(self, id: FileIdentity) -> Result<()> {
        if id.0 != self.device {
            return Err(io::Error::new(
                io::ErrorKind::CrossesDevices,
                "materialization crossed the held workspace device",
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn check_entry(self, parent: &File, name: &str) -> Result<()> {
        self.check_directory(parent)?;
        if let Some(entry) = sys::named_entry_identity(parent, name)? {
            self.check_device(entry.id)?;
        }
        Ok(())
    }

    pub(super) fn check_child(
        self,
        parent: &File,
        name: &str,
        child: &File,
    ) -> Result<FileIdentity> {
        let id = self.check_directory(child)?;
        let entry = sys::named_entry_identity(parent, name)?;
        ensure!(
            entry.is_some_and(|entry| entry.id == id && entry.kind == sys::EntryKind::Directory),
            "workspace directory {name:?} changed during materialization descent"
        );
        Ok(id)
    }

    pub(super) fn open_child(self, parent: &File, name: &str) -> Result<File> {
        let child = sys::open_directory_at(parent, name)?;
        self.check_child(parent, name, &child)?;
        Ok(child)
    }

    pub(super) fn open_optional_child(self, parent: &File, name: &str) -> Result<Option<File>> {
        let child = open_dir_at_optional(parent, name)?;
        if let Some(child) = &child {
            self.check_child(parent, name, child)?;
        }
        Ok(child)
    }

    pub(super) fn open_parent<'a>(self, root: &File, path: &'a str) -> Result<(File, &'a str)> {
        let (ancestors, name) = super::split_leaf(path);
        self.check_directory(root)?;
        let mut directory = root.try_clone()?;
        if !ancestors.is_empty() {
            for component in ancestors.split('/') {
                directory = self.open_child(&directory, component)?;
            }
        }
        Ok((directory, name))
    }
}

/// A batch has mutually exclusive serial and worker sections. The serial
/// reservation covers both sides of a walk, a held mutation parent and a leaf
/// authentication fd. Optional cached fds can use only the balance. Before
/// staging workers start, no cached directory fds are held; divide the same
/// allowance by the full demand of one worker before spawning any of them.
#[derive(Clone, Copy)]
pub(super) struct DescriptorBudget(usize);

impl DescriptorBudget {
    const SERIAL: usize = 6;
    // Output plus a store read's shard, envelope/segment and catalog/generation
    // transient. ContentReader resolves deltas and manifests with sequential
    // reads; it does not retain the individual read fds while streaming.
    const WORKER: usize = 4;

    pub(super) fn measure() -> Result<Self> {
        const HEADROOM: usize = 8;
        Self::from_available(sys::available_descriptors()?.saturating_sub(HEADROOM))
    }

    fn from_available(available: usize) -> Result<Self> {
        ensure!(
            available >= Self::SERIAL.max(Self::WORKER),
            "insufficient descriptor budget for one materialization worker or directory walk"
        );
        Ok(Self(available))
    }

    pub(super) fn workers(self, work_items: usize) -> usize {
        (self.0 / Self::WORKER).min(STAGING_WORKERS).min(work_items)
    }

    fn cached_parents(self) -> usize {
        (self.0 - Self::SERIAL).min(64)
    }

    pub(super) fn inventory_levels(self) -> usize {
        // One held directory plus enumerator per level, in addition to the
        // transient workspace handles reserved for the rest of the serial walk.
        ((self.0 - 2) / 2).min(32)
    }
}

/// Creates the parent directories a batch needs, and makes the links to them
/// durable. A directory is synced once for all the links in it, not once per link:
/// a wide checkout makes thousands of directories in one parent.
///
/// Links that already exist are included, because an interrupted run may have made
/// them without syncing them. Each sync uses the handle through which the link was
/// made or found, so a directory renamed meanwhile is still the one synced.
///
/// The syncs have no order among themselves. Nothing durable refers to these
/// directories until the phase's seal, which comes after all of them; a run
/// interrupted before it walks from the root and syncs every link again.
#[derive(Default)]
pub(super) struct Scaffolding<'a> {
    /// Directories holding a link that is not synced yet.
    pending: Vec<(FileIdentity, File)>,
    /// The links seen in this phase, as parent, name and child: each is synced or its
    /// parent is pending. Remembering only the parent would miss a child that someone
    /// else replaced after the parent was synced.
    links: HashSet<(FileIdentity, &'a str, FileIdentity)>,
    sync_failed: bool,
}

impl<'a> Scaffolding<'a> {
    pub(super) fn reset(&mut self) {
        self.pending.clear();
        self.links.clear();
    }

    /// Opens the parent of `path`, creating what is missing. The links are durable
    /// only after [`Self::flush`].
    pub(super) fn ensure_parent(
        &mut self,
        volume: Volume,
        budget: DescriptorBudget,
        barrier: &PublicationBarrier<'_>,
        root: &File,
        path: &'a str,
    ) -> Result<(File, &'a str)> {
        let (ancestors, name) = super::split_leaf(path);
        let mut directory = root.try_clone()?;
        if ancestors.is_empty() {
            return Ok((directory, name));
        }
        let mut id = volume.check_directory(root)?;
        for component in ancestors.split('/') {
            let (child, created) = match volume.open_optional_child(&directory, component)? {
                Some(child) => (child, false),
                None => {
                    volume.check_directory(&directory)?;
                    mkdirat_new(&directory, component, 0o755)?;
                    barrier.mutated();
                    (volume.open_child(&directory, component)?, true)
                }
            };
            let child_id = sys::directory_identity(&child)?;
            // A new directory can have the inode of one that was just removed.
            if self.links.insert((id, component, child_id)) || created {
                self.defer(budget, barrier, id, directory)?;
            }
            directory = child;
            id = child_id;
        }
        Ok((directory, name))
    }

    fn defer(
        &mut self,
        budget: DescriptorBudget,
        barrier: &PublicationBarrier<'_>,
        id: FileIdentity,
        directory: File,
    ) -> Result<()> {
        if self.pending.iter().any(|(pending, _)| *pending == id) {
            return Ok(());
        }
        let cache = budget.cached_parents();
        if self.pending.len() >= cache {
            self.flush(barrier)?;
        }
        self.pending.push((id, directory));
        if cache == 0 {
            self.flush(barrier)?;
        }
        Ok(())
    }

    /// Syncs the pending directories and closes them.
    pub(super) fn flush(&mut self, barrier: &PublicationBarrier<'_>) -> Result<()> {
        for (_, directory) in self.pending.drain(..) {
            checkpoint("before-scaffolding-directory-sync")?;
            if let Err(error) = barrier.sync_directory(&directory) {
                self.sync_failed = true;
                self.links.clear();
                return Err(error.into());
            }
        }
        Ok(())
    }
}

/// The fd that incurred a sync debt is retained until an fsync succeeds. A
/// spelling can be rebound while another install is in flight; two different
/// inodes reached by the same spelling must each be synced on their own fds.
#[derive(Default)]
pub(super) struct BatchSyncs {
    directories: HashMap<FileIdentity, File>,
    /// A failed spill is a failed seal even if we can finish other syncs later.
    spill_failed: bool,
}

impl BatchSyncs {
    pub(super) fn defer(&mut self, phase: &InstallPhase<'_>, parent: &File) -> Result<()> {
        let id = phase.volume.check_directory(parent)?;
        if self.directories.contains_key(&id) {
            return Ok(());
        }
        let cache = phase.budget.cached_parents();
        if cache == 0 {
            return self.sync_directory(phase, parent);
        }
        if self.directories.len() == cache {
            self.flush_parents(phase)?;
        }
        // If duplicating ever fails, the mutation still owes a sync. Pay it
        // directly rather than dropping the sole handle and claiming a seal.
        match parent.try_clone() {
            Ok(retained) => {
                self.directories.insert(id, retained);
            }
            Err(_) => self.sync_directory(phase, parent)?,
        }
        Ok(())
    }

    pub(super) fn sync_directory(
        &mut self,
        phase: &InstallPhase<'_>,
        directory: &File,
    ) -> Result<()> {
        if let Err(error) = phase.barrier.sync_directory(directory) {
            self.spill_failed = true;
            return Err(error.into());
        }
        Ok(())
    }

    pub(super) fn flush_parents(&mut self, phase: &InstallPhase<'_>) -> Result<()> {
        for (_, directory) in self.directories.drain() {
            if let Err(error) = phase.barrier.sync_directory(&directory) {
                self.spill_failed = true;
                return Err(error.into());
            }
        }
        Ok(())
    }

    /// Recreates the missing parents of `path` for a replayed deletion. The syncs
    /// already owed go first: they can be for directories inside these.
    pub(super) fn recreate_parent<'a>(
        &mut self,
        phase: &InstallPhase<'_>,
        scaffolding: &mut Scaffolding<'a>,
        root: &File,
        path: &'a str,
    ) -> Result<(File, &'a str)> {
        self.flush_parents(phase)?;
        scaffolding.reset();
        let parent = scaffolding
            .ensure_parent(phase.volume, phase.budget, &phase.barrier, root, path)
            .and_then(|parent| {
                scaffolding.flush(&phase.barrier)?;
                Ok(parent)
            });
        self.spill_failed |= scaffolding.sync_failed;
        parent
    }

    #[tracing::instrument(name = "materialization_batch_sync", level = "debug", skip_all)]
    pub(super) fn seal(&mut self, phase: InstallPhase<'_>, tx: &File) -> Result<()> {
        ensure!(
            !self.spill_failed,
            "a required materialization directory sync failed"
        );
        self.flush_parents(&phase)?;
        phase.barrier.sync_directory(tx)?;
        phase.barrier.finish().context(INSTALL_SEAL)?.acknowledge();
        Ok(())
    }
}

pub(super) struct InstallPhase<'a> {
    pub(super) barrier: PublicationBarrier<'a>,
    pub(super) volume: Volume,
    budget: DescriptorBudget,
}

impl<'a> InstallPhase<'a> {
    pub(super) fn new(
        volume: Volume,
        budget: DescriptorBudget,
        progress: &'a File,
    ) -> Result<Self> {
        Ok(Self {
            barrier: PublicationBarrier::new(INSTALL_SEAL, progress)?,
            volume,
            budget,
        })
    }

    pub(super) fn rename(
        &self,
        source: &File,
        source_name: &str,
        destination: &File,
        destination_name: &str,
        how: sys::Rename,
    ) -> Result<()> {
        checked_rename(
            self.volume,
            source,
            source_name,
            destination,
            destination_name,
            how,
        )?;
        self.barrier.mutated();
        Ok(())
    }
}

pub(super) fn checked_rename(
    volume: Volume,
    source: &File,
    source_name: &str,
    destination: &File,
    destination_name: &str,
    how: sys::Rename,
) -> Result<()> {
    volume.check_entry(source, source_name)?;
    volume.check_entry(destination, destination_name)?;
    sys::rename_at(source, source_name, destination, destination_name, how)
        .context("rename materialization leaf")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn same_spelling_rebind_retains_both_dirty_descriptors_and_spills() {
        use wheat_store::publication_fault::capture;

        let temp = tempfile::tempdir().unwrap();
        let root = sys::open_directory(temp.path()).unwrap();
        let witness = tempfile::tempfile_in(temp.path()).unwrap();
        let volume = Volume::new(&root).unwrap();
        let phase = InstallPhase::new(
            volume,
            DescriptorBudget::from_available(8).unwrap(),
            &witness,
        )
        .unwrap();
        mkdirat_new(&root, "parent", 0o700).unwrap();
        let old = volume.open_child(&root, "parent").unwrap();
        let old_id = volume.check_directory(&old).unwrap();
        let mut syncs = BatchSyncs::default();
        syncs.defer(&phase, &old).unwrap();
        sys::rename_at(&root, "parent", &root, "moved", sys::Rename::NoReplace).unwrap();
        mkdirat_new(&root, "parent", 0o700).unwrap();
        let new = volume.open_child(&root, "parent").unwrap();
        let new_id = volume.check_directory(&new).unwrap();
        assert_ne!(old_id, new_id);
        syncs.defer(&phase, &new).unwrap();
        syncs.defer(&phase, &new).unwrap();
        assert_eq!(syncs.directories.len(), 2);
        for (id, held) in &syncs.directories {
            assert_eq!(*id, volume.check_directory(held).unwrap());
        }
        mkdirat_new(&root, "overflow", 0o700).unwrap();
        let overflow = volume.open_child(&root, "overflow").unwrap();
        let (result, sites) = capture(None, || syncs.defer(&phase, &overflow));
        result.unwrap();
        let dir_sync = if cfg!(target_os = "macos") {
            "durability.fsync"
        } else {
            "durability.directory-sync"
        };
        assert_eq!(sites, [dir_sync, dir_sync]);
        assert_eq!(syncs.directories.len(), 1);
        let (result, sites) = capture(Some(0), || syncs.flush_parents(&phase));
        assert!(result.is_err());
        assert_eq!(sites, [dir_sync]);
        // A failed spill cannot be turned into an install receipt by a retry
        // of the final seal in this same phase.
        let (result, sites) = capture(None, || syncs.seal(phase, &root));
        assert!(result.is_err());
        assert!(sites.is_empty());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_directory_is_synced_once_for_all_the_links_made_in_it() {
        use wheat_store::publication_fault::capture;

        const PARENTS: usize = 300;
        let temp = tempfile::tempdir().unwrap();
        let root = sys::open_directory(temp.path()).unwrap();
        let witness = tempfile::tempfile_in(temp.path()).unwrap();
        let volume = Volume::new(&root).unwrap();
        let barrier = PublicationBarrier::new(STAGE_SEAL, &witness).unwrap();
        let paths: Vec<_> = (0..PARENTS).map(|i| format!("tree/p{i}/leaf")).collect();
        // Syncs of the root and `tree` for making every parent, with `available`
        // descriptors and the given paths.
        fn count<'a>(
            (volume, barrier, root): (Volume, &PublicationBarrier<'_>, &File),
            scaffolding: &mut Scaffolding<'a>,
            available: usize,
            paths: &'a [String],
        ) -> usize {
            let budget = DescriptorBudget::from_available(available).unwrap();
            let (result, sites) = capture(None, || {
                for path in paths {
                    scaffolding.ensure_parent(volume, budget, barrier, root, path)?;
                    assert!(scaffolding.pending.len() <= budget.cached_parents());
                }
                scaffolding.flush(barrier)
            });
            result.unwrap();
            assert!(scaffolding.pending.is_empty());
            sites.len()
        }
        let held = (volume, &barrier, &root);
        let new = ["tree/new/leaf".to_owned()];
        let mut scaffolding = Scaffolding::default();
        // Made, then found by the next batch, then found again in the same batch.
        assert_eq!(count(held, &mut scaffolding, 224, &paths), 2);
        scaffolding.reset();
        assert_eq!(count(held, &mut scaffolding, 224, &paths), 2);
        assert_eq!(count(held, &mut scaffolding, 224, &paths), 0);
        // A new link makes a synced directory owe a sync again.
        assert_eq!(count(held, &mut scaffolding, 224, &new), 1);
        // Without a spare descriptor no sync can wait for the next link.
        scaffolding.reset();
        assert_eq!(count(held, &mut scaffolding, 6, &paths), PARENTS + 1);
        assert_eq!(count(held, &mut scaffolding, 6, &paths), 0);

        scaffolding.reset();
        let budget = DescriptorBudget::from_available(224).unwrap();
        let (result, _) = capture(Some(0), || {
            scaffolding.ensure_parent(volume, budget, &barrier, &root, "tree/failed/leaf")?;
            scaffolding.flush(&barrier)
        });
        assert!(result.is_err() && scaffolding.sync_failed);
    }

    /// Someone else can move a directory while a batch is being staged. The link to
    /// what took its place is owed a sync, though its parent was synced before.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_link_replaced_after_its_parent_was_synced_is_synced_again() {
        use wheat_store::publication_fault::capture;

        let temp = tempfile::tempdir().unwrap();
        let root = sys::open_directory(temp.path()).unwrap();
        let witness = tempfile::tempfile_in(temp.path()).unwrap();
        let volume = Volume::new(&root).unwrap();
        let barrier = PublicationBarrier::new(STAGE_SEAL, &witness).unwrap();
        let mut scaffolding = Scaffolding::default();
        // No cached parents: every sync that is owed happens at once.
        let budget = DescriptorBudget::from_available(6).unwrap();
        let mut syncs = |path| {
            let (result, sites) = capture(None, || {
                scaffolding.ensure_parent(volume, budget, &barrier, &root, path)
            });
            result.unwrap();
            sites.len()
        };
        assert_eq!(syncs("a/first"), 1);
        assert_eq!(syncs("a/second"), 0);
        sys::rename_at(&root, "a", &root, "b", sys::Rename::NoReplace).unwrap();
        mkdirat_new(&root, "a", 0o700).unwrap();
        assert_eq!(syncs("a/third"), 1, "another directory under the same name");
        assert_eq!(syncs("b/leaf"), 1, "the same directory under another name");
        assert_eq!(syncs("a/fourth") + syncs("b/other"), 0);
    }

    /// Counts the handles `BatchSyncs` holds, not the descriptors of the process:
    /// other tests can run in it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn batch_sync_bounds_retained_directory_handles() {
        let temp = tempfile::tempdir().unwrap();
        let root = sys::open_directory(temp.path()).unwrap();
        let witness = tempfile::tempfile_in(temp.path()).unwrap();
        let volume = Volume::new(&root).unwrap();
        let budget = DescriptorBudget::from_available(224).unwrap();
        let phase = InstallPhase::new(volume, budget, &witness).unwrap();
        let mut syncs = BatchSyncs::default();
        let mut most = 0;
        for i in 0..super::super::MAX_BATCH_INSTALLS {
            let name = format!("dir-{i}");
            mkdirat_new(&root, &name, 0o700).unwrap();
            syncs
                .defer(&phase, &volume.open_child(&root, &name).unwrap())
                .unwrap();
            most = most.max(syncs.directories.len());
        }
        assert_eq!(most, 64);
        syncs.seal(phase, &root).unwrap();
        assert!(syncs.directories.is_empty());
    }

    #[test]
    fn descriptor_reservations_leave_room_for_serial_work_and_full_workers() {
        assert!(DescriptorBudget::from_available(5).is_err());
        for (available, workers, parents) in [(6, 1, 0), (40, 10, 34), (224, 32, 64)] {
            let budget = DescriptorBudget::from_available(available).unwrap();
            assert_eq!(budget.workers(256), workers);
            assert_eq!(budget.cached_parents(), parents);
            assert!(workers * DescriptorBudget::WORKER <= available);
            assert!(parents + DescriptorBudget::SERIAL <= available);
        }
    }
}
