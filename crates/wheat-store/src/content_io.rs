//! Authenticated content access for executable Wheat operations.

use wheat_core::{ContentId, ContentIo, VerifiedContent};

use crate::{ContentStore, ContentStoreError};

impl ContentIo for ContentStore {
    type Error = ContentStoreError;

    fn resolve(&self, id: ContentId) -> Result<VerifiedContent, Self::Error> {
        self.get_verified(id)
    }

    fn confirm(&self, id: ContentId) -> Result<(), Self::Error> {
        ContentStore::confirm(self, id)
    }

    fn known_length(&self, id: ContentId) -> Result<Option<u64>, Self::Error> {
        self.observe().logical_length(id).map(Some)
    }

    fn store_generated(&self, content: VerifiedContent<&[u8]>) -> Result<(), Self::Error> {
        self.put_verified(content)
    }
}
/// Content access for checking a claimed result, never for admitting a write.
pub(crate) struct ReplayContent<'a>(pub(crate) &'a ContentStore);

impl wheat_core::edit_application::ContentSource for ReplayContent<'_> {
    type Error = ContentStoreError;

    fn resolve(&mut self, id: ContentId) -> Result<VerifiedContent, Self::Error> {
        self.0.get_verified(id)
    }

    fn confirm(&mut self, id: ContentId) -> Result<Option<VerifiedContent>, Self::Error> {
        self.0.confirm_readable(id).map(|()| None)
    }

    fn logical_length(&mut self, id: ContentId) -> Result<Option<u64>, Self::Error> {
        self.0.known_length(id)
    }
}
