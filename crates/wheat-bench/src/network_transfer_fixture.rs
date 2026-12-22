//! Shared `network_export` / `network_import` workload, also built natively
//! by the standalone transfer comparison on macOS.

use std::path::Path;

use anyhow::Result;
use wheat_core::{Repository, RepositoryLocationRecord, Tree};
use wheat_store::{Durability, LocalPublicationStore, PackedObjectStore, RepositoriesDirectory};

use super::history::{Layout, Scratch, create_at};

/// A network of one repository of `changes` changes and a fork of it, in `root`.
pub(crate) struct Built {
    pub(crate) repositories: RepositoriesDirectory,
    pub(crate) location: RepositoryLocationRecord,
}

/// Builds the network the cases export, with the changes' content in the network's own
/// store.
pub(crate) async fn build_network(root: &Path, changes: usize) -> Result<Built> {
    let repositories = RepositoriesDirectory::new(root);
    let placed = repositories.create_empty("owner/repo", "main").await?;
    let network = repositories.network(placed.location.network);
    let base = Repository::new(Tree::new()).base_view().id;
    let mut head = placed.head;
    let mut effective = base;

    let objects = PackedObjectStore::open_deferred(network.storage())?;
    let scratch = Scratch {
        content: objects.content_store(),
        objects,
        heads: LocalPublicationStore::with_durability(
            network.head(placed.location.repository),
            Durability::Deferred,
        ),
    };
    let mutator = scratch.mutator();
    for index in 0..changes {
        (head, effective) = create_at(
            &mutator,
            &scratch.content,
            head,
            base,
            effective,
            index,
            Layout::Spread,
        )
        .await?;
    }
    // Closing a deferred store publishes what it wrote ahead into its segments.
    let Scratch {
        objects, content, ..
    } = scratch;
    drop(content);
    objects.close()?;
    repositories.fork("owner/repo", "fork/repo")?;
    Ok(Built {
        repositories,
        location: placed.location,
    })
}
