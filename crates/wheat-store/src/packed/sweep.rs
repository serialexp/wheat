//! Pool garbage collection's sweep of a packed store, and the pins that keep what it
//! removes readable for readers that began before it
//! (`docs/design/wheat-network-maintenance.md`, "Open question 8").
//!
//! The store's readers share an [`Epoch`]; a pin is a hold on the current one. A
//! sweep publishes the segments it rewrote, moves the loose objects it removes into
//! a directory of its own under [`RETIRED_DIRECTORY`], hands both to the epoch that
//! was current, and links it to the next. Pins can read retirements from every
//! subsequent sweep without changing the live object lookup path. A crash
//! leaves segment files no catalog names and the retired directory, which the next
//! open removes.

use super::super::{
    catalog::{Keep, RetiredSegments, build_collection},
    loose_files::encode_name,
};
use super::*;
use crate::{
    CollectableStructure, ObjectMarks, StorePin, SweepReport, structure_gc::RemovedObjects,
};

/// Where a sweep moves the loose objects it removes, under the store's directory.
pub(crate) const RETIRED_DIRECTORY: &str = "retired";

/// What the store's readers read since the last sweep, and, once a sweep replaced
/// it, what that sweep removed.
#[derive(Default)]
pub(super) struct Epoch {
    /// Set by the sweep that ends the epoch. A sweep holds it from before it
    /// publishes until what it removed is in place, so a reader that missed an
    /// object meanwhile waits here rather than finding nothing.
    retired: Mutex<Option<Retired>>,
}

impl Epoch {
    fn take_successor(&mut self) -> Option<Arc<Self>> {
        self.retired
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()?
            .successor
            .take()
    }
}

impl Drop for Epoch {
    fn drop(&mut self) {
        // Drop a long chain without recursing through the last owning Arcs.
        let mut next = self.take_successor();
        while let Some(mut epoch) = next.and_then(Arc::into_inner) {
            next = epoch.take_successor();
        }
    }
}

/// What a sweep removed, readable through any older live epoch.
struct Retired {
    segments: RetiredSegments,
    /// The loose objects removed, moved into a directory removed with this.
    loose: Option<RetiredLoose>,
    successor: Option<Arc<Epoch>>,
}

/// An epoch owns the held parent and child, so pins and drop never reopen a
/// path through a replaced `retired` or `sweep-*` entry.
struct RetiredLoose {
    parent: PrivateDirectory,
    name: String,
    directory: PrivateDirectory,
}

impl RetiredLoose {
    fn create(root: &PrivateDirectory) -> io::Result<Self> {
        let parent = root.provision_child(OsStr::new(RETIRED_DIRECTORY), false)?;
        loop {
            let name = format!("sweep-{}", uuid::Uuid::new_v4().simple());
            match parent.create_directory(OsStr::new(&name)) {
                Ok(directory) => {
                    return Ok(Self {
                        parent,
                        name,
                        directory,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn read(&self, id: ObjectId) -> Result<Option<StoredObject>, ObjectStoreError> {
        let mut prefix = [0; 2];
        let mut suffix = [0; 62];
        let object = (|| {
            let shard = self
                .directory
                .open_child(encode_name(&id.as_bytes()[..1], &mut prefix))?;
            let file = shard.read_file(encode_name(&id.as_bytes()[1..], &mut suffix))?;
            LooseObjectStore::verify_file(id, file)
        })();
        match object {
            Ok(object) => Ok(Some(object)),
            Err(ObjectStoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl Drop for RetiredLoose {
    fn drop(&mut self) {
        // No pin survives a crash; any leftover payload is retried on open.
        // The holder is intentionally deferred, unlike source shard settlement.
        let _ = self
            .parent
            .remove_directory(OsStr::new(&self.name), &self.directory);
    }
}

impl RemovedObjects for Epoch {
    fn removed_object(&self, id: ObjectId) -> Result<Option<StoredObject>, ObjectStoreError> {
        let mut next = None;
        loop {
            let epoch = next.as_deref().unwrap_or(self);
            let mut guard = epoch.retired.lock().map_err(|_| {
                ObjectStoreError::Backend("a sweep failed while it held the retired store".into())
            })?;
            let Some(retired) = guard.as_mut() else {
                return Ok(None);
            };
            if let Some(object) = retired.get(id)? {
                return Ok(Some(object));
            }
            let successor = retired.successor.clone();
            drop(guard); // Never hold two epoch locks together.
            let Some(successor) = successor else {
                return Ok(None);
            };
            next = Some(successor);
        }
    }
}

impl Retired {
    fn get(&mut self, id: ObjectId) -> Result<Option<StoredObject>, ObjectStoreError> {
        if let Some(payload) = self
            .segments
            .get(METADATA_NAMESPACE, *id.as_bytes())
            .map_err(object_catalog_error)?
        {
            let kind = ObjectKind::from_code(payload.kind()).ok_or_else(|| {
                ObjectStoreError::Integrity("packed metadata has an unknown object kind".into())
            })?;
            return Ok(Some(StoredObject {
                id,
                kind,
                canonical_bytes: payload.into_bytes().into(),
            }));
        }
        if let Some(loose) = &self.loose {
            return loose.read(id);
        }
        Ok(None)
    }
}

impl PackedEngine {
    fn current_epoch(&self) -> Arc<Epoch> {
        // The lock guards a pointer swap only, so a poisoned one holds a whole value.
        self.epoch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn start_epoch(&self, next: Arc<Epoch>) {
        *self
            .epoch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
    }
}

/// Removes what a crash left of the retired directory: no pin outlives the process.
pub(super) fn remove_retired(root: &PrivateDirectory) -> io::Result<()> {
    let name = OsStr::new(RETIRED_DIRECTORY);
    if let Some(retired) = if_present(root.open_child(name))? {
        root.remove_directory(name, &retired)?;
    }
    Ok(())
}

fn marks_error(error: rusqlite::Error) -> ObjectStoreError {
    ObjectStoreError::Backend(format!("the sweep's marks failed: {error}"))
}

impl CollectableStructure for PackedObjectStore {
    fn pin(&self) -> StorePin {
        StorePin::new(self.engine.current_epoch())
    }

    /// Rewrites the sealed segments keeping the marked objects and every content
    /// record, then retires the unmarked loose objects. The rewrite runs without the
    /// catalog's lock, so reads go on beside it; the lock is held to publish.
    #[tracing::instrument(level = "debug", skip_all)]
    fn sweep(&self, marks: &ObjectMarks) -> Result<SweepReport, ObjectStoreError> {
        let sources = self
            .catalog()?
            .begin_collection()
            .map_err(object_catalog_error)?;
        marks.begin().map_err(marks_error)?;
        let mut keep = |record: &ListedRecord| -> Result<Keep, CatalogError> {
            if record.namespace == METADATA_NAMESPACE && !marks.contains(&record.digest)? {
                return Ok(Keep::Drop);
            }
            Ok(if marks.first_copy(record.namespace, &record.digest)? {
                Keep::Copy
            } else {
                Keep::Duplicate
            })
        };
        let built = tracing::debug_span!("build_collection").in_scope(|| {
            build_collection(
                sources,
                &mut keep,
                RepackOptions::default().target_segment_bytes,
            )
        });
        let committed = marks.commit().map_err(marks_error);
        let built = built.map_err(object_catalog_error)?;
        committed?;
        let counts = built.counts;

        // Readers pinned before now read what this removes through `old`; one that
        // misses an object from here on waits on `retired` until it is in place.
        let old = self.engine.current_epoch();
        let mut retired = old.retired.lock().map_err(|_| {
            ObjectStoreError::Backend("an earlier sweep failed while it held its epoch".into())
        })?;
        let mut catalog = self.catalog()?;
        let content = catalog.content_generation();
        let segments = catalog
            .publish_collection_head(built, content)
            .map_err(object_catalog_error)?;
        let mut report = SweepReport {
            objects_kept: counts.objects_kept,
            object_bytes_kept: counts.object_bytes_kept,
            objects_dropped: counts.objects_dropped,
            object_bytes_dropped: counts.object_bytes_dropped,
            content_records_kept: counts.content_kept,
            segments_before: segments.segments as u64,
            segment_bytes_before: segments.bytes,
            segments_after: counts.segments_written,
            segment_bytes_after: counts.bytes_written,
            ..SweepReport::default()
        };
        let successor = Arc::new(Epoch::default());
        let retired = retired.insert(Retired {
            segments,
            loose: None,
            successor: Some(Arc::clone(&successor)),
        });
        let result = (|| {
            catalog.finish_collection().map_err(object_catalog_error)?;

            let mut unmarked = Vec::new();
            for id in catalog
                .loose_ids(LooseKind::Object)
                .map_err(object_catalog_error)?
            {
                if !marks.contains(&id).map_err(marks_error)? {
                    unmarked.push(id);
                }
            }
            if unmarked.is_empty() {
                return Ok(report);
            }
            let mut retirement = catalog
                .track_loose_retirement()
                .map_err(object_catalog_error)?;
            let recorded = catalog
                .intend_loose_removals(LooseKind::Object, &unmarked, &mut retirement)
                .map_err(object_catalog_error)?;
            let holder = retired
                .loose
                .insert(RetiredLoose::create(&self.engine.loose.root)?);
            let barrier = catalog.loose_namespace_barrier("store.packed-loose-object.sweep")?;
            (
                report.loose_objects_retired,
                report.loose_object_bytes_retired,
            ) = self.engine.loose.retire(
                LooseKind::Object,
                &recorded,
                Some(&holder.directory),
                barrier.as_ref(),
            )?;
            super::finish_loose_retirement(barrier, &recorded)?;
            settle_removed_loose(&mut catalog, LooseKind::Object, &recorded)
                .map_err(object_catalog_error)?;
            retirement.finish();
            Ok(report)
        })();
        // Include pins taken during loose retirement in the ending epoch, even
        // if cleanup returned an error after replacing the catalog.
        self.engine.start_epoch(successor);
        result
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn epoch_metadata_has_fixed_size_independent_of_removed_loose_objects() {
        eprintln!(
            "epoch payload: {} bytes; loose holder: {} bytes",
            size_of::<Epoch>(),
            size_of::<RetiredLoose>()
        );
        // Types are deliberately fixed-size; the retired loose payload is on
        // disk, not a per-object cache hung off each epoch.
        assert!(size_of::<Epoch>() <= 256);
    }

    #[test]
    fn epoch_drop_and_recovery_use_held_retired_parents() {
        let root = tempfile::tempdir().unwrap();
        let held = PrivateDirectory::open(root.path(), false).unwrap();
        let holder = RetiredLoose::create(&held).unwrap();
        let name = holder.name.clone();
        let old = root.path().join(RETIRED_DIRECTORY);
        let displaced = root.path().join("displaced");
        let leaf = OsStr::new("payload");
        holder.directory.create_file(leaf).unwrap();
        fs::rename(&old, &displaced).unwrap();
        fs::create_dir_all(old.join(&name)).unwrap();
        fs::write(old.join(&name).join(leaf), b"replacement").unwrap();
        drop(holder);
        assert!(!displaced.join(&name).exists());
        assert_eq!(
            fs::read(old.join(&name).join(leaf)).unwrap(),
            b"replacement"
        );

        // Process-local retirement evidence may disappear after a crash. An
        // actual retired tree (even after a partial drop) is replayable.
        for _ in 0..2 {
            remove_retired(&held).unwrap();
            assert!(!old.exists());
            assert!(displaced.is_dir());
        }
    }
}
