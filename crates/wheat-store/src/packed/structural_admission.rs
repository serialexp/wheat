//! Structural admission: select a record's exact published source under the
//! catalog, then read, decode and verify it after the catalog is released.
use std::sync::OnceLock;

use super::super::{catalog::AdmissionError, content_read::SelectedSegmentRecord};
use super::*;

enum SelectedObject {
    Segment(SelectedSegmentRecord),
    Loose(File),
}

/// One walk's view of the physical representation, unset until its first read.
#[derive(Default)]
struct StructuralEpoch(OnceLock<u64>);

impl StructuralEpoch {
    /// Call only inside an admission. Records read before a repack, collection
    /// or retirement do not acknowledge the store that replaced them.
    fn bind(&self, current: u64) -> Result<(), ObjectStoreError> {
        if *self.0.get_or_init(|| current) == current {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "packed representation changed during structural admission",
        )
        .into())
    }
}

impl SettledEngine<'_> {
    /// Checks the locator, the settled-loose row and the physical source in one
    /// window. In particular, the ordinary read fallback must not adopt a
    /// pending leaf.
    #[tracing::instrument(level = "debug", skip_all)]
    fn select_admitted_object(
        &self,
        id: ObjectId,
        epoch: &StructuralEpoch,
    ) -> Result<SelectedObject, ObjectStoreError> {
        self.engine.catalog.admit(object_catalog_error, |catalog| {
            epoch
                .bind(catalog.representation_epoch())
                .map_err(AdmissionError::Other)?;
            if let Some(record) = catalog.select_metadata(*id.as_bytes())? {
                return Ok(SelectedObject::Segment(record));
            }
            if !catalog.settled_loose(LooseKind::Object, id.as_bytes())? {
                return Err(AdmissionError::Other(ObjectStoreError::Missing(id)));
            }
            self.engine
                .objects
                .open_existing(id)
                .map(SelectedObject::Loose)
                .map_err(AdmissionError::Other)
        })
    }

    fn admitted_object(
        &self,
        id: ObjectId,
        epoch: &StructuralEpoch,
    ) -> Result<StoredObject, ObjectStoreError> {
        let object = match self.select_admitted_object(id, epoch)? {
            SelectedObject::Loose(file) => LooseObjectStore::verify_file(id, file)?,
            SelectedObject::Segment(record) => {
                let payload = record
                    .read()
                    .map_err(|error| object_catalog_error(error.into()))?;
                let kind = ObjectKind::from_code(payload.kind()).ok_or_else(|| {
                    ObjectStoreError::Integrity("packed metadata has an unknown object kind".into())
                })?;
                StoredObject {
                    id,
                    kind,
                    canonical_bytes: payload.into_bytes().into(),
                }
            }
        };
        if let Some(trace) = &self.engine.trace {
            trace.object_get(object.kind as u8, object.canonical_bytes.len());
        }
        Ok(object)
    }
}

struct PackedStructuralAdmission<'a> {
    settled: SettledEngine<'a>,
    epoch: StructuralEpoch,
}

#[async_trait]
impl crate::StructuralAdmission for PackedStructuralAdmission<'_> {
    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        self.settled.admitted_object(id, &self.epoch)
    }

    fn finish(&self) -> Result<(), ObjectStoreError> {
        if self.epoch.0.get().is_none() {
            return Ok(());
        }
        let catalog = self
            .settled
            .engine
            .catalog
            .exclusive()
            .map_err(object_catalog_error)?;
        self.epoch.bind(catalog.representation_epoch())
    }
}

#[async_trait]
impl crate::StructuralPublicationStore for PackedObjectStore {
    async fn get_admitted(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        self.engine
            .settled()
            .ok_or_else(|| {
                ObjectStoreError::Backend(
                    "deferred packed store has no structural publication authority".into(),
                )
            })?
            .admitted_object(id, &StructuralEpoch::default())
    }

    fn begin_admission(&self) -> Option<Box<dyn crate::StructuralAdmission + '_>> {
        Some(Box::new(PackedStructuralAdmission {
            settled: self.engine.settled()?,
            epoch: StructuralEpoch::default(),
        }))
    }
}
