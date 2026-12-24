//! Physical content admission in bounded catalog windows. Hold physical
//! handles/ranges beyond each window; never hold catalog authority while
//! reading payloads, expanding a manifest, resolving a delta, or hashing.

use super::super::{
    catalog::AdmissionError,
    content_read::SelectedSegmentContent,
    generation_reader::{ColdGeneration, LoadedGeneration, SelectedEnvelope},
};
use super::*;

/// Why a content admission window ended without an answer.
pub(super) enum ContentRefusal {
    /// It needs generation metadata that is not loaded. [`PackedEngine::admit_content`]
    /// loads it without the catalog and runs the window again.
    Cold(ColdGeneration),
    Store(ContentStoreError),
}

pub(super) type ContentAdmissionError = AdmissionError<ContentRefusal>;

impl From<ContentStoreError> for ContentAdmissionError {
    fn from(error: ContentStoreError) -> Self {
        Self::Other(ContentRefusal::Store(error))
    }
}

/// Call only inside an admission, before selecting any record against the
/// catalog. A cold-pack retry must check the same authority again.
pub(super) fn bind_generation(
    epoch: &CheckedContentEpoch,
    generation: PhysicalContentGeneration,
) -> Result<(), ContentAdmissionError> {
    match epoch.get() {
        Some(expected) if expected != generation => Err(ContentStoreError::Io(io::Error::new(
            io::ErrorKind::WouldBlock,
            "content generation changed during checked validation",
        ))
        .into()),
        Some(_) => Ok(()),
        None => {
            epoch.set(Some(generation));
            Ok(())
        }
    }
}

enum SelectedContent {
    Generation(SelectedEnvelope),
    Segment(SelectedSegmentContent),
    Loose(std::fs::File),
}

impl PackedEngine {
    /// Runs `select` in catalog windows, loading any cold segment or generation
    /// metadata it asks for between them. `select` runs again from the top
    /// after each load. A load is installed in the same window that retries, so
    /// each one gets `select` past the record that asked for it.
    pub(super) fn admit_content<T>(
        &self,
        id: ContentId,
        mut select: impl FnMut(&mut PackedCatalog) -> Result<T, ContentAdmissionError>,
    ) -> Result<T, ContentStoreError> {
        let mut loaded: Option<LoadedGeneration> = None;
        loop {
            let admitted = self.catalog.admit(
                |error| ContentRefusal::Store(content_catalog_error(id, error)),
                |catalog| {
                    if let Some(loaded) = loaded.take()
                        && loaded.authority() == catalog.content_generation()
                    {
                        GenerationReader::install(&mut *self.lock_generation()?, loaded);
                    }
                    select(catalog)
                },
            );
            let cold = match admitted {
                Ok(value) => return Ok(value),
                Err(ContentRefusal::Store(error)) => return Err(error),
                Err(ContentRefusal::Cold(cold)) => cold,
            };
            let authority = cold.authority();
            match cold.load(id) {
                Ok(metadata) => loaded = Some(metadata),
                // A repack may have retired the generation meanwhile. Then the
                // window runs again against its successor.
                Err(error) => {
                    let current = self
                        .catalog
                        .exclusive()
                        .map_err(|error| content_catalog_error(id, error))?
                        .content_generation();
                    if current == authority {
                        return Err(error);
                    }
                }
            }
        }
    }

    /// `lookup` in the selected generation, from metadata already loaded; what
    /// is not loaded is asked for rather than read here.
    pub(super) fn with_admitted_generation<T>(
        &self,
        id: ContentId,
        generation: PhysicalContentGeneration,
        lookup: impl FnOnce(&mut GenerationReader) -> Result<Option<T>, ContentStoreError>,
    ) -> Result<Option<T>, ContentAdmissionError> {
        if generation == super::super::catalog::no_content_generation() {
            return Ok(None);
        }
        let mut cached = self.lock_generation()?;
        let cold = match cached.as_ref().filter(|reader| reader.matches(generation)) {
            Some(reader) => reader.cold_shard(id),
            None => Some(ColdGeneration::Index {
                root: Arc::clone(&self.loose.root),
                authority: generation,
            }),
        };
        if let Some(cold) = cold {
            return Err(AdmissionError::Other(ContentRefusal::Cold(cold)));
        }
        Ok(lookup(
            cached.as_mut().expect("a matching reader is cached"),
        )?)
    }

    fn select_admitted_content(
        &self,
        catalog: &mut PackedCatalog,
        id: ContentId,
    ) -> Result<Option<SelectedContent>, ContentAdmissionError> {
        if let Some(record) =
            self.with_admitted_generation(id, catalog.content_generation(), |reader| {
                reader.select(id)
            })?
        {
            return Ok(Some(SelectedContent::Generation(record)));
        }
        if let Some(record) = catalog.select_content(*id.as_bytes())? {
            return Ok(Some(SelectedContent::Segment(record)));
        }
        if catalog.settled_loose_content(id.as_bytes())? {
            return Ok(Some(SelectedContent::Loose(
                self.content.open_local_envelope(id)?,
            )));
        }
        Ok(None)
    }

    fn read_selected_content(
        &self,
        id: ContentId,
        selected: SelectedContent,
    ) -> Result<StoredContent, ContentStoreError> {
        let stored = match selected {
            SelectedContent::Generation(record) => record.read(id)?.into(),
            SelectedContent::Segment(record) => record
                .read()
                .map_err(|error| content_catalog_error(id, error.into()))?
                .into_content()
                .map(StoredContent::Verified)
                .expect("a selected content entry never decodes as metadata"),
            SelectedContent::Loose(file) => crate::content_store::read_envelope(&file, id)?.into(),
        };
        if let Some(trace) = &self.trace {
            trace.content_get(stored.stored_length());
        }
        Ok(stored)
    }

    #[tracing::instrument(level = "debug", skip_all)]
    fn select_content_block(
        &self,
        first: ContentId,
        ids: impl Iterator<Item = ContentId> + Clone,
        selected: &mut Vec<(ContentId, SelectedContent)>,
    ) -> Result<PhysicalContentGeneration, ContentStoreError> {
        // Cold metadata interrupts the window. It resumes where it stopped: a
        // block can span more shards than the generation reader keeps open, so
        // starting over could evict each one before it is used again. Any change
        // of the published representation does start it over.
        let mut resume = None;
        self.admit_content(first, |catalog| {
            catalog.prepare_write()?;
            let live = (catalog.content_generation(), catalog.representation_epoch());
            let done = match &mut resume {
                Some((bound, done)) if *bound == live => done,
                resume => {
                    selected.clear();
                    &mut resume.insert((live, 0)).1
                }
            };
            for id in ids.clone().skip(*done) {
                if let Some(record) = self.select_admitted_content(catalog, id)? {
                    selected.push((id, record));
                }
                *done += 1;
            }
            Ok(live.0)
        })
    }

    #[tracing::instrument(level = "debug", skip_all)]
    fn select_content_record(
        &self,
        id: ContentId,
        epoch: &CheckedContentEpoch,
    ) -> Result<SelectedContent, ContentStoreError> {
        self.admit_content(id, |catalog| {
            catalog.prepare_write()?;
            bind_generation(epoch, catalog.content_generation())?;
            self.select_admitted_content(catalog, id)?
                .ok_or_else(|| ContentStoreError::Missing(id).into())
        })
    }

    pub(super) fn checked_content(
        &self,
        id: ContentId,
        epoch: &CheckedContentEpoch,
    ) -> Result<StoredContent, ContentStoreError> {
        self.read_selected_content(id, self.select_content_record(id, epoch)?)
    }
}

impl SettledEngine<'_> {
    pub(super) fn verify_content_block(
        &self,
        ids: &[ContentId],
        proven: &mut HashSet<ContentId>,
    ) -> Result<(), ContentStoreError> {
        let Some(&first) = ids.first() else {
            return Ok(());
        };
        let mut selected = Vec::with_capacity(ids.len());
        let generation = self.engine.select_content_block(
            first,
            ids.iter().copied().filter(|id| !proven.contains(id)),
            &mut selected,
        )?;
        let epoch = CheckedContentEpoch::new(Some(generation));
        for (id, record) in selected {
            if proven.contains(&id) {
                continue;
            }
            let stored = self.engine.read_selected_content(id, record)?;
            // An exact selected inode is pinned for its physical read. Never
            // compose one logical record from two published content generations.
            ContentStore::verify_checked_record(id, stored, |dependency| {
                self.engine.checked_content(dependency, &epoch)
            })?;
            proven.insert(id);
        }
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::RepositoryPublisher;
    use futures::executor::block_on;
    use wheat_core::{FileKind, FileValue, Repository, Tree};

    #[tokio::test(flavor = "current_thread")]
    async fn verify_present_for_write_rejects_a_repack_between_manifest_and_chunks() {
        check_repack_between_manifest_and_chunks(verify_present_for_write).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confirm_rejects_a_repack_between_manifest_and_chunk_presence_checks() {
        check_repack_between_manifest_and_chunks(ContentStore::confirm).await;
    }

    /// A sweep replaces the segments but removes no content, so a walk may span one.
    #[tokio::test(flavor = "current_thread")]
    async fn a_content_walk_may_span_a_sweep_which_removes_no_content() {
        for check in [verify_present_for_write, ContentStore::confirm] {
            let checked = change_between_manifest_and_chunks(check, |store, head, _| {
                let (generation, representation) = authority(store);
                let heads = [((), head.read().unwrap().envelope)].into_iter().collect();
                block_on(async {
                    let validated = crate::validate_heads(store, heads).await.unwrap();
                    let heads = [((), head.read().unwrap().envelope)].into_iter().collect();
                    crate::collect_structure(store, &validated, &heads, Default::default())
                        .await
                        .unwrap();
                });
                assert_eq!(authority(store).0, generation);
                assert_ne!(authority(store).1, representation);
            })
            .await;
            checked.unwrap();
        }
    }

    type Check = fn(&ContentStore, ContentId) -> Result<(), ContentStoreError>;

    fn verify_present_for_write(
        content: &ContentStore,
        id: ContentId,
    ) -> Result<(), ContentStoreError> {
        assert!(content.verify_present_for_write(id)?);
        Ok(())
    }

    fn authority(store: &PackedObjectStore) -> (PhysicalContentGeneration, u64) {
        let catalog = store.catalog().unwrap();
        (catalog.content_generation(), catalog.representation_epoch())
    }

    async fn check_repack_between_manifest_and_chunks(check: Check) {
        let checked = change_between_manifest_and_chunks(check, move |store, head, id| {
            let old = authority(store).0;
            let plan = block_on(store.plan_repack(head, RepackOptions::default())).unwrap();
            store.execute_repack(head, plan).unwrap();
            assert_ne!(authority(store).0, old);
            check(&store.content_store(), id).unwrap();
        })
        .await;
        assert!(
            matches!(&checked, Err(ContentStoreError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock),
            "old walk unexpectedly returned {checked:?}"
        );
    }

    /// Runs `check` on chunked content, and `change` on another thread between the
    /// read of its manifest and the first look at its chunks.
    async fn change_between_manifest_and_chunks(
        check: Check,
        change: impl FnOnce(&PackedObjectStore, &LocalPublicationStore, ContentId) + Send + 'static,
    ) -> Result<(), ContentStoreError> {
        use crate::packed::trace::test_content_reads::{ReadWork, capture};
        use std::{cell::Cell, rc::Rc};

        let temp = tempfile::tempdir().unwrap();
        let (store, _trace) = PackedObjectStore::create_traced(temp.path().join("store")).unwrap();
        let content = store.content_store();
        let head = LocalPublicationStore::new(temp.path().join("head"));
        let id = content
            .put(&vec![
                0xa5;
                wheat_core::CHUNKED_CONTENT_THRESHOLD as usize + 1
            ])
            .unwrap();
        assert!(content.chunk_manifest(id).unwrap().is_some());
        let tree = Tree::from([(
            "payload".into(),
            FileValue {
                content: id,
                kind: FileKind::Regular,
            },
        )]);
        RepositoryPublisher::new(&store, &content, &head)
            .initialize(&Repository::new(tree))
            .await
            .unwrap();
        let changed = Rc::new(Cell::new(false));
        let checked = capture(
            {
                let store = store.clone();
                let changed = Rc::clone(&changed);
                let mut change = Some(change);
                move |work| {
                    if !matches!(work, ReadWork::Payload) {
                        return;
                    }
                    let Some(change) = change.take() else { return };
                    // The first payload is the selected manifest; its dependency
                    // reads have not started. Fail rather than hang if the read
                    // unexpectedly holds catalog authority.
                    assert!(!store.engine.catalog.test_writer_held());
                    let store = store.clone();
                    let head = head.clone();
                    std::thread::spawn(move || change(&store, &head, id))
                        .join()
                        .unwrap();
                    changed.set(true);
                }
            },
            async { check(&content, id) },
        )
        .await;
        assert!(
            changed.get(),
            "the first payload read must trigger the change"
        );
        drop(content);
        store.close().unwrap();
        checked
    }

    #[tokio::test]
    async fn checked_dependencies_refuse_a_replaced_content_generation() {
        let temp = tempfile::tempdir().unwrap();
        let store = PackedObjectStore::create(temp.path().join("store")).unwrap();
        let content = store.content_store();
        let head = LocalPublicationStore::new(temp.path().join("head"));
        let id = content.put(b"retained across repack").unwrap();
        let tree = Tree::from([(
            "payload".into(),
            FileValue {
                content: id,
                kind: FileKind::Regular,
            },
        )]);
        RepositoryPublisher::new(&store, &content, &head)
            .initialize(&Repository::new(tree))
            .await
            .unwrap();
        let mut selected = Vec::new();
        let old = store
            .engine
            .select_content_block(id, std::iter::once(id), &mut selected)
            .unwrap();
        let (_, original) = selected.pop().unwrap();

        let plan = store
            .plan_repack(&head, RepackOptions::default())
            .await
            .unwrap();
        store.execute_repack(&head, plan).unwrap();
        assert_ne!(store.catalog().unwrap().content_generation(), old);
        // The retained descriptor still authenticates its exact old bytes;
        // fetching any dependency against that stale generation must fail.
        store.engine.read_selected_content(id, original).unwrap();
        assert!(
            matches!(store.engine.select_content_record(id, &CheckedContentEpoch::new(Some(old))),
            Err(ContentStoreError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock)
        );
        store
            .engine
            .checked_content(id, &CheckedContentEpoch::default())
            .unwrap();
        drop(content);
        store.close().unwrap();
    }
}
