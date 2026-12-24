//! Separate read observations from write admission evidence.

use std::collections::HashSet;

use wheat_core::ContentId;

use crate::{ContentStore, ContentStoreError, Durability, PublicationBarrier};

/// A read-only view of records visible through a content store. Observation
/// does not synchronize a loose file or require its writer to have settled it.
#[derive(Clone, Copy)]
pub struct ContentObservation<'a>(pub(crate) &'a ContentStore);

impl ContentObservation<'_> {
    #[must_use]
    pub fn observed_contains(self, id: ContentId) -> bool {
        self.0.observed_contains(id)
    }

    pub fn logical_length(self, id: ContentId) -> Result<u64, ContentStoreError> {
        self.0.logical_length(id)
    }

    pub fn existing_ids(self, ids: &[ContentId]) -> Result<HashSet<ContentId>, ContentStoreError> {
        self.0.existing_ids(ids)
    }
}

/// Affirmative evidence from a content backend that `id` may be used by a
/// write without rewriting that record. Only checked presence produces it.
/// This is neither a pin against collection nor proof about another store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub struct ContentPresenceProof(ContentId);

impl ContentPresenceProof {
    #[must_use]
    pub fn id(self) -> ContentId {
        self.0
    }
}

/// Checked evidence for one request. Membership returns a proof, deliberately
/// not the same `HashSet<ContentId>` type as the observation API.
#[derive(Debug)]
#[must_use]
pub struct ContentPresenceBatch {
    proven: HashSet<ContentId>,
}

impl ContentPresenceBatch {
    pub(crate) fn checked(proven: HashSet<ContentId>) -> Self {
        Self { proven }
    }

    #[must_use]
    pub fn proof(&self, id: ContentId) -> Option<ContentPresenceProof> {
        self.proven.get(&id).copied().map(ContentPresenceProof)
    }
}

/// Maximum keys in one backend admission, independently of caller batch size.
pub(crate) const PRESENCE_BATCH_KEYS: usize = 32;

/// Accumulates namespaces for the exact held records read by one checked
/// traversal. A block retains at most 32 shard handles plus one witness;
/// canonical bytes still stream in their original order, one record at a time.
pub(crate) struct LooseDependencyBatch<'a> {
    root: &'a crate::PrivateDirectory,
    settle: bool,
    seen: HashSet<ContentId>,
    shards: Vec<(u8, crate::PrivateDirectory)>,
    barrier: Option<PublicationBarrier<'static>>,
    pending: usize,
}

impl<'a> LooseDependencyBatch<'a> {
    /// Admission always settles exact held backing, regardless of the policy
    /// under which its inode was created or opened.
    pub(crate) fn new(root: &'a crate::PrivateDirectory) -> Self {
        Self::for_write(root, Durability::Durable)
    }

    /// A private deferred write checks its dependencies without acknowledging
    /// them. Only `new` may be used to issue publication evidence.
    pub(crate) fn for_write(root: &'a crate::PrivateDirectory, durability: Durability) -> Self {
        Self {
            root,
            settle: durability == Durability::Durable,
            seen: HashSet::new(),
            shards: Vec::new(),
            barrier: None,
            pending: 0,
        }
    }

    pub(crate) fn read(
        &mut self,
        id: ContentId,
    ) -> Result<crate::content_store::StoredContent, ContentStoreError> {
        use crate::content_store::{loose_name, missing_io, read_envelope};
        let mut scratch = [0; 64];
        let (prefix, leaf) = loose_name(id, &mut scratch);
        let key = id.as_bytes()[0];
        let existing = self.shards.iter().find(|(held, _)| *held == key);
        let opened = match existing {
            None => Some(
                self.root
                    .open_child(prefix)
                    .map_err(|error| missing_io(id, error))?,
            ),
            Some(_) => None,
        };
        let shard = existing
            .map(|(_, shard)| shard)
            .or(opened.as_ref())
            .expect("held shard");
        let file = shard
            .read_file(leaf)
            .map_err(|error| missing_io(id, error))?;
        let stored = read_envelope(&file, id)?.into();
        if self.settle && !self.seen.contains(&id) {
            if let Some(barrier) = &self.barrier {
                barrier.sync_regular_file(&file)?;
            } else {
                let barrier =
                    PublicationBarrier::with_owned_witness("store.loose-content.presence", file)?;
                barrier.check_private_directory(self.root)?;
                barrier.sync_witness_file()?;
                self.barrier = Some(barrier);
            }
            self.seen.insert(id);
            if let Some(shard) = opened {
                self.shards.push((key, shard));
            }
            self.pending += 1;
            if self.pending == PRESENCE_BATCH_KEYS {
                self.flush()?;
            }
        }
        Ok(stored)
    }

    pub(crate) fn flush(&mut self) -> Result<(), ContentStoreError> {
        if let Some(barrier) = self.barrier.take() {
            for (_, shard) in &self.shards {
                barrier.sync_private_directory(shard)?;
            }
            barrier.sync_private_ancestors(self.root)?;
            barrier.finish()?.acknowledge();
        }
        self.pending = 0;
        self.shards.clear();
        Ok(())
    }

    pub(crate) fn finish_window(&mut self) -> Result<(), ContentStoreError> {
        self.flush()?;
        self.seen.clear();
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::publication_fault::capture;

    #[test]
    fn first_head_cannot_publish_deferred_loose_content_when_file_sync_fails() {
        use crate::{
            Durability, LocalPublicationStore, LooseObjectStore, PublicationError,
            PublicationStore, RepositoryHead, RepositoryPublisher, RepositoryReader,
            publication_fault::capture_named,
        };
        use futures::executor::block_on;
        use wheat_core::{FileKind, FileValue, Repository, Tree, ViewLabelManifestRecord};

        let dir = tempfile::tempdir().unwrap();
        let objects = LooseObjectStore::new(dir.path().join("objects"));
        let content =
            ContentStore::with_durability(dir.path().join("content"), Durability::Deferred);
        let heads = LocalPublicationStore::new(dir.path().join("head"));
        let (written, sites) = capture_named("durability.file-sync", || {
            content.put(b"deferred first head content")
        });
        let id = written.unwrap();
        assert!(!sites.contains(&"durability.file-sync"), "{sites:?}");
        let repository = Repository::new(Tree::from([(
            "file".to_owned(),
            FileValue {
                content: id,
                kind: FileKind::Regular,
            },
        )]));
        let labels = ViewLabelManifestRecord::new([("main", repository.base_view().id)]).unwrap();
        let publisher = RepositoryPublisher::new(&objects, &content, &heads);
        let state = block_on(publisher.prepare(&repository)).unwrap().state.id;
        let envelope = block_on(publisher.stage_envelope(state, &labels)).unwrap();
        let reader = RepositoryReader::new(&objects, &content);
        block_on(reader.validate_envelope(envelope)).unwrap();

        // Do not let a failure writing the head itself satisfy this test. The
        // receipt must fail before it can initialize a head.
        let (prepared, sites) = capture_named("durability.file-sync", || {
            block_on(publisher.prepare_initial_head(RepositoryHead::initial(envelope), |_| {}))
        });
        assert!(
            prepared.is_err(),
            "first head gained publication authority over deferred content with file sync faulted: {sites:?}"
        );
        assert!(matches!(heads.read(), Err(PublicationError::Missing)));
    }

    #[test]
    fn standalone_presence_batches_namespace_barriers_and_distinguishes_misses() {
        let dir = tempfile::tempdir().unwrap();
        let store = ContentStore::new(dir.path().join("store"));
        let installed = (0..(PRESENCE_BATCH_KEYS * 2 + 1))
            .map(|i| store.put(&i.to_le_bytes()).unwrap())
            .collect::<Vec<_>>();
        let missing = ContentId::of(b"absent from the test store");
        let mut queried = installed.clone();
        queried.extend([installed[0], missing]);
        let (result, calls) = capture(None, || store.prove_present_many(&queried));
        let proven = result.unwrap();
        assert!(installed.iter().all(|&id| proven.proof(id).is_some()));
        assert!(proven.proof(missing).is_none());
        assert_eq!(
            calls
                .iter()
                .filter(|&&site| site == "durability.device-flush")
                .count(),
            3
        );
        let first_flush = calls
            .iter()
            .position(|&site| site == "durability.device-flush")
            .unwrap();
        let (readable, calls) = capture(Some(0), || store.confirm_readable(installed[0]));
        readable.unwrap();
        assert!(
            calls.is_empty(),
            "read-only replay must not attempt a barrier"
        );
        let (failed, _) = capture(Some(first_flush), || store.prove_present_many(&queried));
        assert!(failed.is_err(), "a failed witness cannot return any proofs");
    }
}
