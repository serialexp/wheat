//! Structural read authority for real repository heads.
use async_trait::async_trait;
use wheat_core::{ObjectId, RepositoryEnvelopeId};

use crate::{
    DeltaStep, ImmutableObjectStore, ObjectStoreError, RepositoryPublicationError, StoredObject,
    StructuralDelta,
};

/// A backend that can read structural objects from its durable write destination.
///
/// A successful read authenticates the requested object's identity and kind and
/// excludes process-local buffers, unsealed segments, and unsettled writes. This
/// is a separate capability from `ImmutableObjectStore::get`, which may return
/// provisional bytes for a lookup by the same ID. Implementations must return
/// the admitted bytes, not a subsequent diagnostic read of the same ID. The
/// caller must still hold the normal repository/pool guard against collection.
#[async_trait]
pub trait StructuralPublicationStore: Send + Sync {
    async fn get_admitted(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError>;
    /// Begin a grouped acknowledgment when the backend needs one.
    fn begin_admission(&self) -> Option<Box<dyn StructuralAdmission + '_>> {
        None
    }
}

/// A group of structural reads whose backing is acknowledged together.
/// Its reads are provisional until `finish` succeeds.
#[async_trait]
pub trait StructuralAdmission: Send + Sync {
    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError>;
    fn finish(&self) -> Result<(), ObjectStoreError>;
}

/// Adapter used to run existing validators entirely on destination bytes.
/// Bootstrap validation creates canonical empty roots, so the adapter sends
/// those writes to the original store; reads still require admitted backing.
pub(crate) struct AdmittedObjects<'a> {
    objects: &'a dyn ImmutableObjectStore,
    authority: &'a dyn StructuralPublicationStore,
    admission: Option<Box<dyn StructuralAdmission + 'a>>,
}

impl<'a> AdmittedObjects<'a> {
    pub(crate) fn new<O: ImmutableObjectStore>(
        objects: &'a O,
    ) -> Result<Self, RepositoryPublicationError> {
        let authority = objects
            .structural_publication_store()
            .ok_or(RepositoryPublicationError::NoStructuralPublicationStore)?;
        Ok(Self {
            objects,
            authority,
            admission: authority.begin_admission(),
        })
    }

    pub(crate) fn finish(&self) -> Result<(), ObjectStoreError> {
        if let Some(admission) = &self.admission {
            admission.finish()?;
        }
        Ok(())
    }

    /// Check just the new structural closure of a transition that already has
    /// semantic validation, trusting the installed predecessor. The fetch walk
    /// skips unchanged subgraphs and uses bounded pairing scratch: this is not
    /// another walk of the retained history or a second semantic replay.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(crate) async fn require_transition(
        self,
        old: RepositoryEnvelopeId,
        new: RepositoryEnvelopeId,
    ) -> Result<(), RepositoryPublicationError> {
        let mut delta = StructuralDelta::new(&self, Some(old), new, Default::default());
        while let Some(step) = delta.next().await? {
            if let DeltaStep::Missing(ids) = step {
                let first = ids.into_iter().next().expect("missing batch is nonempty");
                return Err(RepositoryPublicationError::MissingObject(first));
            }
        }
        self.finish()?;
        Ok(())
    }
}

#[async_trait]
impl ImmutableObjectStore for AdmittedObjects<'_> {
    async fn put_if_absent(&self, id: ObjectId, bytes: &[u8]) -> Result<(), ObjectStoreError> {
        self.objects.put_if_absent(id, bytes).await
    }

    async fn get(&self, id: ObjectId) -> Result<StoredObject, ObjectStoreError> {
        match &self.admission {
            Some(admission) => admission.get(id).await,
            None => self.authority.get_admitted(id).await,
        }
    }

    async fn exists_many(&self, ids: &[ObjectId]) -> Result<Vec<bool>, ObjectStoreError> {
        let mut present = Vec::with_capacity(ids.len());
        for &id in ids {
            present.push(match self.get(id).await {
                Ok(_) => true,
                Err(ObjectStoreError::Missing(_)) => false,
                Err(error) => return Err(error),
            });
        }
        Ok(present)
    }
}
/// Check structural backing only, after storing a previously validated result.
/// The predecessor must be a trusted published head of this destination.
impl<O: ImmutableObjectStore> crate::RepositoryReader<'_, O> {
    pub async fn require_admitted_structure(
        &self,
        trusted: RepositoryEnvelopeId,
        proposed: RepositoryEnvelopeId,
    ) -> Result<(), RepositoryPublicationError> {
        AdmittedObjects::new(self.objects)?
            .require_transition(trusted, proposed)
            .await
    }
}
