use anyhow::{Context, Result};

use crate::{
    local::LocalRepository, materialization::WorkspaceLock, workspace_metadata::WorkspaceMetadata,
};

/// Complete or discard a workspace publication intent after an interrupted repository CAS.
#[tracing::instrument(name = "recover_selection", level = "debug", skip_all)]
pub fn recover(
    root: &std::path::Path,
    lock: &WorkspaceLock,
    repository: &LocalRepository,
    metadata: &mut WorkspaceMetadata,
) -> Result<()> {
    let Some(pending) = metadata.pending_repository_operation.clone() else {
        return Ok(());
    };
    let expected = pending.expected_head.into();
    let proposed = pending.proposed_head.into();
    let head = repository.heads.read_for_recovery(expected, proposed)?;
    if head == proposed {
        metadata.complete_repository_operation();
    } else {
        anyhow::ensure!(
            head == expected,
            "pending workspace operation is unresolved after unrelated repository advancement"
        );
        metadata.pending_repository_operation = None;
    }
    metadata
        .replace_prepared_in(lock.control())
        .context("prepare recovered workspace operation")?
        .publish()
        .map_err(|error| anyhow::anyhow!(error))?;
    crate::workspace_registry_service::reconcile(root, &metadata.store.path, metadata)
}
