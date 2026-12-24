use std::sync::{Mutex, PoisonError};

use crate::{PublicationError, PublicationStore, RepositoryHead};

/// A stage's tip, the head its builds read and publish to. Publishing to it moves it
/// in memory; nothing about it is durable.
#[derive(Debug)]
pub struct PrivateStageHead(Mutex<RepositoryHead>);

impl PrivateStageHead {
    #[must_use]
    pub fn new(base: RepositoryHead) -> Self {
        Self(Mutex::new(base))
    }

    #[must_use]
    pub fn get(&self) -> RepositoryHead {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl PublicationStore for PrivateStageHead {
    fn read(&self) -> Result<RepositoryHead, PublicationError> {
        Ok(self.get())
    }

    fn initialize(&self, _: RepositoryHead) -> Result<(), PublicationError> {
        Err(PublicationError::Io(std::io::Error::other(
            "a stage starts on the head it was opened on",
        )))
    }

    fn compare_and_advance(
        &self,
        expected: RepositoryHead,
        proposed: RepositoryHead,
    ) -> Result<(), PublicationError> {
        let mut tip = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if *tip != expected {
            return Err(PublicationError::Stale {
                expected,
                actual: *tip,
            });
        }
        if expected.generation.checked_add(1) != Some(proposed.generation) {
            return Err(PublicationError::InvalidGeneration);
        }
        *tip = proposed;
        Ok(())
    }
}
