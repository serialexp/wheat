use std::{ffi::OsStr, io, sync::Mutex};

use async_trait::async_trait;
use wheat_core::ObjectId;

use super::{LooseObjectStore, PrivateDirectory};
use crate::{
    Durability, ObjectStoreError, PublicationBarrier, StoredObject, StructuralAdmission,
    StructuralPublicationStore,
};

// A publication walk may touch all 256 shards, but must work even with a low
// descriptor limit. Reuse already-held shards in a window and acknowledge the
// remainder before releasing the handles. Never scan unrelated files.
const MAX_HELD_SHARDS: usize = 16;

struct LooseStructuralAdmission<'a> {
    store: &'a LooseObjectStore,
    state: Mutex<AdmissionState>,
}

#[derive(Default)]
struct AdmissionState {
    root: Option<PrivateDirectory>,
    shards: Vec<(u8, PrivateDirectory)>,
    barrier: Option<PublicationBarrier<'static>>,
    terminal_failed: bool,
}

impl AdmissionState {
    fn sync_shards(&mut self) -> Result<(), ObjectStoreError> {
        if !self.shards.is_empty() {
            crate::publication_fault::before("structure.loose-shard-window")?;
            if let Some(barrier) = &self.barrier {
                for (_, shard) in &self.shards {
                    barrier.sync_private_directory(shard)?;
                }
            }
            self.shards.clear();
        }
        Ok(())
    }
}

impl LooseStructuralAdmission<'_> {
    fn new(store: &LooseObjectStore) -> LooseStructuralAdmission<'_> {
        LooseStructuralAdmission {
            store,
            state: Mutex::new(AdmissionState::default()),
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, AdmissionState>, ObjectStoreError> {
        self.state.lock().map_err(|_| {
            ObjectStoreError::Io(io::Error::other("loose structural admission poisoned"))
        })
    }
}

#[async_trait]
impl StructuralAdmission for LooseStructuralAdmission<'_> {
    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        let mut state = self.lock()?;
        let missing = |error: io::Error| match error.kind() {
            io::ErrorKind::NotFound => ObjectStoreError::Missing(id),
            _ => ObjectStoreError::Io(error),
        };
        let encoded = id.to_string();
        let prefix = id.as_bytes()[0];
        let position = state.shards.iter().position(|(key, _)| *key == prefix);
        let shard = if let Some(position) = position {
            &state.shards[position].1
        } else {
            if state.shards.len() == MAX_HELD_SHARDS {
                state.sync_shards()?;
            }
            if state.root.is_none() {
                state.root = Some(self.store.open_root(false).map_err(missing)?);
            }
            let shard = state
                .root
                .as_ref()
                .expect("held above")
                .open_child(OsStr::new(&encoded[..2]))
                .map_err(missing)?;
            state.shards.push((prefix, shard));
            &state.shards.last().expect("just pushed").1
        };
        let file = shard
            .read_file(OsStr::new(&encoded[2..]))
            .map_err(missing)?;
        // A constructor describes future writes, not the origin of this
        // inode. Submit each selected inode before acknowledging any names.
        if let Some(barrier) = &state.barrier {
            barrier.sync_regular_file(&file)?;
            LooseObjectStore::verify_file(id, file)
        } else {
            let object = LooseObjectStore::verify_file(id, file.try_clone()?)?;
            let barrier =
                PublicationBarrier::with_owned_witness("store.loose-structure.admission", file)?;
            barrier.check_private_directory(state.root.as_ref().expect("held above"))?;
            barrier.sync_witness_file()?;
            state.barrier = Some(barrier);
            Ok(object)
        }
    }

    fn finish(&self) -> Result<(), ObjectStoreError> {
        let mut state = self.lock()?;
        if state.terminal_failed {
            return Err(io::Error::other("loose structural admission must be retried").into());
        }
        state.sync_shards()?;
        if let Some(barrier) = &state.barrier {
            barrier.sync_private_ancestors(state.root.as_ref().expect("held above"))?;
        }
        if let Some(barrier) = state.barrier.take() {
            state.terminal_failed = true;
            barrier.finish()?.acknowledge();
            state.terminal_failed = false;
        }
        Ok(())
    }
}

#[async_trait]
impl StructuralPublicationStore for LooseObjectStore {
    async fn get_admitted(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        if self.durability != Durability::Durable {
            return Err(ObjectStoreError::Integrity(
                "deferred loose metadata cannot authorize a head".into(),
            ));
        }
        let admission = LooseStructuralAdmission::new(self);
        let object = admission.get(id).await?;
        admission.finish()?;
        Ok(object)
    }

    fn begin_admission(&self) -> Option<Box<dyn StructuralAdmission + '_>> {
        (self.durability == Durability::Durable)
            .then(|| Box::new(LooseStructuralAdmission::new(self)) as Box<dyn StructuralAdmission>)
    }
}
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use wheat_core::{ContentId, EditOperation, EditRecord, FileKind, FileValue, Repository, Tree};

    #[test]
    fn durable_reopen_cannot_admit_deferred_loose_metadata_when_file_sync_fails() {
        use crate::publication_fault::capture_named;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        let closure = Repository::new(Tree::new()).canonical_closure();
        let record = &closure.objects[0];
        let (written, sites) = capture_named("durability.file-sync", || {
            let deferred = LooseObjectStore::with_durability(&root, Durability::Deferred);
            block_on(deferred.put(&record.bytes))
        });
        assert_eq!(written.unwrap(), record.id);
        assert!(!sites.contains(&"durability.file-sync"), "{sites:?}");

        let reopened = LooseObjectStore::new(&root);
        let (admitted, sites) = capture_named("durability.file-sync", || {
            block_on(reopened.get_admitted(record.id))
        });
        assert!(
            admitted.is_err(),
            "durable reopen admitted a deferred inode with file sync faulted: {sites:?}"
        );
    }

    #[test]
    fn loose_admission_acknowledges_held_shards_before_granting_authority() {
        let dir = tempfile::tempdir().unwrap();
        let store = LooseObjectStore::new(dir.path().join("objects"));
        let closure = Repository::new(Tree::new()).canonical_closure();
        let record = &closure.objects[0];
        block_on(store.put(&record.bytes)).unwrap();
        let admission = store.begin_admission().unwrap();
        assert_eq!(block_on(admission.get(record.id)).unwrap().id, record.id);
        let (result, sites) = crate::publication_fault::capture(Some(1), || admission.finish());
        assert!(result.is_err());
        assert!(!sites.is_empty());
        admission.finish().unwrap();
    }

    #[test]
    fn loose_admission_reuses_shards_and_bounds_namespace_windows() {
        let dir = tempfile::tempdir().unwrap();
        let store = LooseObjectStore::new(dir.path().join("objects"));
        let value = FileValue {
            content: ContentId::of(b"value"),
            kind: FileKind::Regular,
        };
        let mut shards = [false; 256];
        let mut ids = Vec::new();
        // 33 distinct shards, each requested twice in the same window.
        for n in 0..1024 {
            let edit = EditRecord::new(
                format!("file-{n}"),
                EditOperation::ExactFile {
                    expected: None,
                    replacement: Some(value),
                },
            )
            .unwrap();
            let id: ObjectId = edit.id().into();
            let seen = &mut shards[id.as_bytes()[0] as usize];
            if std::mem::replace(seen, true) {
                continue;
            }
            ids.push(block_on(store.put(&edit.canonical_bytes())).unwrap());
            if ids.len() == 2 * MAX_HELD_SHARDS + 1 {
                break;
            }
        }
        assert_eq!(ids.len(), 2 * MAX_HELD_SHARDS + 1);
        let admission = store.begin_admission().unwrap();
        let (result, sites) = crate::publication_fault::capture(None, || {
            block_on(async {
                for id in ids {
                    admission.get(id).await?;
                    admission.get(id).await?;
                }
                admission.finish()
            })
        });
        result.unwrap();
        assert_eq!(
            sites
                .iter()
                .filter(|site| **site == "structure.loose-shard-window")
                .count(),
            3
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            sites
                .iter()
                .filter(|site| **site == "durability.device-flush")
                .count(),
            1
        );
    }
}
