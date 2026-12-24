//! Publication metadata is separate from the executable reference repository.
use crate::{
    ImmutableObjectStore, IncrementBudget, PublicationError, PublicationStore, RepositoryHead,
    RepositoryPublicationError, RepositoryPublisher, RepositoryReader, RetainedSetStore,
    repository_verify::CompleteValidation, structural_admission::AdmittedObjects,
};
use wheat_core::{
    RepositoryEnvelopeId, RepositoryEnvelopeRecord, RepositoryStateId, ViewLabelManifestRecord,
};
type Result<T> = std::result::Result<T, RepositoryPublicationError>;
/// A first head verified against the physical destination, not an overlay's
/// provisional bytes. Publish while holding the store's normal write/GC guard.
#[must_use]
pub struct PreparedInitialHead<'a, P> {
    head: RepositoryHead,
    publications: &'a P,
    _objects: AdmittedObjects<'a>,
    _content: &'a crate::ContentStore,
}

impl<P: PublicationStore> PreparedInitialHead<'_, P> {
    /// Initialize only the publication store selected by the publisher at preparation.
    ///
    /// ```compile_fail,E0061
    /// use wheat_store::{LocalPublicationStore, PreparedInitialHead};
    ///
    /// fn redirect(prepared: PreparedInitialHead<'_, LocalPublicationStore>,
    ///             other: &LocalPublicationStore) {
    ///     prepared.initialize(other).unwrap();
    /// }
    /// ```
    pub fn initialize(self) -> Result<RepositoryHead> {
        self.publications.initialize(self.head)?;
        Ok(self.head)
    }
}

impl<'a, O: ImmutableObjectStore> RepositoryReader<'a, O> {
    pub async fn validate_envelope(
        &self,
        id: RepositoryEnvelopeId,
    ) -> Result<RepositoryEnvelopeRecord> {
        self.validate_envelope_with_observer(id, |_| {}).await
    }

    pub async fn validate_envelope_with_observer<F>(
        &self,
        id: RepositoryEnvelopeId,
        observer: F,
    ) -> Result<RepositoryEnvelopeRecord>
    where
        F: FnMut(crate::RepositoryValidationPhase),
    {
        self.validate_envelope_mode(id, CompleteValidation::ReadOnly, observer)
            .await
    }

    /// Full verification for a proposed head, including checked publication
    /// evidence for every content member. Any verified staging overlay used
    /// here must be sealed before the caller publishes the head.
    pub async fn validate_envelope_for_publication<F>(
        &self,
        id: RepositoryEnvelopeId,
        observer: F,
    ) -> Result<RepositoryEnvelopeRecord>
    where
        F: FnMut(crate::RepositoryValidationPhase),
    {
        self.validate_envelope_mode(id, CompleteValidation::Staged, observer)
            .await
    }

    /// Verify the complete envelope from durable backing without authorizing a head write.
    pub async fn validate_durable_envelope<F>(
        &self,
        id: RepositoryEnvelopeId,
        observer: F,
    ) -> Result<()>
    where
        F: FnMut(crate::RepositoryValidationPhase),
    {
        self.admit_durable_envelope(id, observer).await?;
        Ok(())
    }

    async fn admit_durable_envelope<F>(
        &self,
        id: RepositoryEnvelopeId,
        observer: F,
    ) -> Result<AdmittedObjects<'a>>
    where
        F: FnMut(crate::RepositoryValidationPhase),
    {
        let objects = AdmittedObjects::new(self.objects)?;
        RepositoryReader::new(&objects, self.content)
            .validate_envelope_mode(id, CompleteValidation::Durable, observer)
            .await?;
        objects.finish()?;
        Ok(objects)
    }

    pub(crate) async fn validate_envelope_mode<F>(
        &self,
        id: RepositoryEnvelopeId,
        mode: CompleteValidation,
        observer: F,
    ) -> Result<RepositoryEnvelopeRecord>
    where
        F: FnMut(crate::RepositoryValidationPhase),
    {
        let envelope = self.envelope(id).await?;
        self.validate_complete_mode(envelope.state, mode, observer)
            .await?;
        self.validate_envelope_labels(&envelope).await?;
        Ok(envelope)
    }

    pub(crate) async fn validate_envelope_labels(
        &self,
        envelope: &RepositoryEnvelopeRecord,
    ) -> Result<()> {
        let state = self.state(envelope.state).await?;
        let labels = self.view_label_manifest(envelope.labels).await?;
        let retained = RetainedSetStore::new(self.objects);
        for label in labels.labels.values() {
            if !retained
                .contains(state.retained_views, label.view.into())
                .await?
            {
                return Err(RepositoryPublicationError::InvalidReferences(
                    "view label target not retained",
                ));
            }
            self.view(label.view).await?;
        }
        Ok(())
    }
}
impl<'a, O: ImmutableObjectStore, P: PublicationStore> RepositoryPublisher<'a, O, P> {
    pub async fn prepare_envelope(
        &self,
        state: RepositoryStateId,
        labels: &ViewLabelManifestRecord,
    ) -> Result<RepositoryEnvelopeId> {
        self.prepare_envelope_with_validation_observer(state, labels, |_| {})
            .await
    }

    pub async fn prepare_envelope_with_validation_observer<F>(
        &self,
        state: RepositoryStateId,
        labels: &ViewLabelManifestRecord,
        observer: F,
    ) -> Result<RepositoryEnvelopeId>
    where
        F: FnMut(crate::RepositoryValidationPhase),
    {
        self.objects
            .put_if_absent(labels.id().into(), &labels.canonical_bytes())
            .await?;
        let id = self.prepare_envelope_unchecked(state, labels.id()).await?;
        RepositoryReader::new(self.objects, self.content)
            .validate_durable_envelope(id, observer)
            .await?;
        Ok(id)
    }

    /// Stores `state` with `labels` as an envelope without validating it, for
    /// [`Self::publish_envelope`], which validates what it adds to the head it replaces.
    pub async fn stage_envelope(
        &self,
        state: RepositoryStateId,
        labels: &ViewLabelManifestRecord,
    ) -> Result<RepositoryEnvelopeId> {
        self.objects
            .put_if_absent(labels.id().into(), &labels.canonical_bytes())
            .await?;
        self.prepare_envelope_unchecked(state, labels.id()).await
    }

    pub(crate) async fn prepare_envelope_unchecked(
        &self,
        state: RepositoryStateId,
        labels: wheat_core::ViewLabelManifestId,
    ) -> Result<RepositoryEnvelopeId> {
        let envelope = RepositoryEnvelopeRecord { state, labels };
        self.objects
            .put_if_absent(envelope.id().into(), &envelope.canonical_bytes())
            .await?;
        Ok(envelope.id())
    }
    /// Authenticate the first head's complete backing before initializing this
    /// publisher's head store. Preserves the incoming generation.
    pub async fn prepare_initial_head<F>(
        &self,
        head: RepositoryHead,
        observer: F,
    ) -> Result<PreparedInitialHead<'a, P>>
    where
        F: FnMut(crate::RepositoryValidationPhase),
    {
        let objects = RepositoryReader::new(self.objects, self.content)
            .admit_durable_envelope(head.envelope, observer)
            .await?;
        Ok(PreparedInitialHead {
            head,
            publications: self.publications,
            _objects: objects,
            _content: self.content,
        })
    }

    pub async fn initialize_envelope(&self, root: RepositoryEnvelopeId) -> Result<RepositoryHead> {
        self.prepare_initial_head(RepositoryHead::initial(root), |_| {})
            .await?
            .initialize()
    }

    /// Explicit view-label publication. Ordinary model publication preserves
    /// the authenticated old manifest through `publish_root` instead.
    ///
    /// The head it replaces was validated, so only what `root` adds to it is: the
    /// changed labels, and the history when the state changed too.
    pub async fn publish_envelope(
        &self,
        expected: RepositoryHead,
        root: RepositoryEnvelopeId,
    ) -> Result<RepositoryHead> {
        let actual = self.publications.read()?;
        if actual != expected {
            return Err(PublicationError::Stale { expected, actual }.into());
        }
        let objects = AdmittedObjects::new(self.objects)?;
        RepositoryReader::new(&objects, self.content)
            .validate_increment_mode(expected.envelope, root, IncrementBudget::STANDARD, false)
            .await?;
        objects.finish()?;
        let proposed = expected.next(root)?;
        self.publications.compare_and_advance(expected, proposed)?;
        Ok(proposed)
    }
}
