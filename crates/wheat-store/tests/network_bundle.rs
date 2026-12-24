//! Exporting a fork network as a bundle: structure apart from content.

use crate::network_support::{Fixture, built, files_under, names};

use std::{collections::BTreeSet, fs, path::Path};

use uuid::Uuid;
use wheat_core::{ContentId, decode_repository_head};
use wheat_store::{
    BundleError, ContentStore, ExportLimits, NetworkDirectory, RepositoryDirectoryError,
    bundle_structure_directory, read_bundle_content_chunk, read_bundle_manifest,
};

#[tokio::test]
async fn an_exported_network_has_its_structure_every_head_and_its_content_once() {
    let built = built().await;
    let fixture = &built.fixture;
    let bundle = fixture.root().join("bundle");
    let source = fixture.content.content_store();

    // The network's store is not open here, but the content store is, as in a server.
    let export = fixture
        .repositories
        .export_network(built.network_id, &bundle)
        .unwrap();
    let copied = export
        .files()
        .iter()
        .map(|file| file.path.as_str())
        .collect::<Vec<_>>();
    assert!(
        copied.contains(&"storage/packed/catalog.head"),
        "{copied:?}"
    );
    assert_eq!(
        copied
            .iter()
            .filter(|path| path.ends_with("repository.head"))
            .count(),
        2
    );
    assert!(!bundle.exists(), "nothing is in place before finish");
    let manifest = export.finish(&source).await.unwrap();

    // Nothing a running store keeps is left in it, and nothing else is beside it.
    let wire_files = || {
        let mut files = files_under(&bundle);
        files.sort();
        files
    };
    let before = wire_files();
    for name in &before {
        assert!(
            name != "catalog.lock" && !name.starts_with("catalog-locator.sqlite3"),
            "{name} is in the bundle"
        );
    }
    assert_eq!(names(fixture.root()), ["bundle", "repos"]);

    assert_eq!(read_bundle_manifest(&bundle).unwrap(), manifest);
    assert_eq!(manifest.network, built.network_id);
    assert_eq!(manifest.repositories, built.repositories);
    let mut listed = Vec::new();
    let mut bytes = 0;
    for index in 0..manifest.content_chunks.len() {
        for entry in read_bundle_content_chunk(&bundle, &manifest, index).unwrap() {
            listed.push(ContentId::from_digest(entry.id));
            bytes += entry.bytes;
        }
    }
    let mut sorted = listed.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(listed, sorted, "listed in order, each once");
    assert_eq!(listed.into_iter().collect::<BTreeSet<_>>(), built.contents);
    assert_eq!(manifest.content_count, 4);
    assert_eq!(manifest.content_bytes, bytes);

    // The wire structure carries the same heads. The import fixture checks
    // reachable structure and content through the verified bundle reader;
    // don't open either wire store as an ordinary writable store here.
    assert!(
        manifest
            .files
            .iter()
            .all(|file| !file.path.contains("catalog-locator.sqlite3"))
    );
    let copy = NetworkDirectory::new(bundle_structure_directory(&bundle));
    assert_eq!(copy.repositories().unwrap(), built.repositories);
    for (repository, head) in built.repositories.iter().zip(&built.heads) {
        let bytes = fs::read(copy.head(*repository)).unwrap();
        let actual = decode_repository_head(&bytes).unwrap();
        assert_eq!(actual.generation, head.generation);
        assert_eq!(actual.envelope, head.envelope);
    }

    // Exercise the read-only wire reader on this exact export, which must remain
    // locator-free even after its logical content has been consumed.
    let target = Fixture::new();
    let names = built
        .repositories
        .iter()
        .zip(["target/one", "target/two"])
        .map(|(&id, name)| (id, name.to_owned()))
        .collect::<Vec<_>>();
    let content = target.content.content_store();
    target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap();
    for id in &built.contents {
        assert_eq!(content.get(*id).unwrap(), source.get(*id).unwrap());
    }
    assert_eq!(wire_files(), before);
}

#[tokio::test]
async fn a_small_chunk_and_batch_give_the_same_list_in_more_pieces() {
    let built = built().await;
    let fixture = &built.fixture;
    let source = fixture.content.content_store();
    let whole = fixture.root().join("whole");
    let pieces = fixture.root().join("pieces");

    let one = fixture
        .repositories
        .export_network(built.network_id, &whole)
        .unwrap()
        .finish(&source)
        .await
        .unwrap();
    let many = fixture
        .repositories
        .export_network(built.network_id, &pieces)
        .unwrap()
        .finish_with(
            &source,
            ExportLimits {
                chunk_entries: 3,
                batch_bytes: 1,
                batch_blobs: 2,
            },
        )
        .await
        .unwrap();

    assert_eq!(one.content_chunks.len(), 1);
    assert_eq!(many.content_chunks.len(), 2);
    assert_eq!(many.content_count, one.content_count);
    let read = |bundle: &Path, manifest| {
        (0..many.content_chunks.len().max(one.content_chunks.len()))
            .filter_map(|index| read_bundle_content_chunk(bundle, manifest, index).ok())
            .flatten()
            .collect::<Vec<_>>()
    };
    assert_eq!(read(&whole, &one), read(&pieces, &many));
    assert_eq!(read(&pieces, &many).len(), 4);
}

#[tokio::test]
async fn a_tampered_chunk_is_not_read() {
    let built = built().await;
    let fixture = &built.fixture;
    let bundle = fixture.root().join("bundle");
    let manifest = fixture
        .repositories
        .export_network(built.network_id, &bundle)
        .unwrap()
        .finish(&fixture.content.content_store())
        .await
        .unwrap();
    let chunk = bundle.join("content.list/000000");
    let mut bytes = fs::read(&chunk).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&chunk, bytes).unwrap();

    assert!(matches!(
        read_bundle_content_chunk(&bundle, &manifest, 0),
        Err(BundleError::Mismatch(_))
    ));
}

#[tokio::test]
async fn refusals_and_failures_leave_nothing_behind() {
    let built = built().await;
    let fixture = &built.fixture;
    let source = fixture.content.content_store();
    let bundle = fixture.root().join("bundle");

    // A network that is not there.
    assert!(matches!(
        fixture
            .repositories
            .export_network(Uuid::from_u128(9), &bundle),
        Err(BundleError::Missing(_))
    ));
    // A destination that is.
    fs::create_dir(&bundle).unwrap();
    assert!(matches!(
        fixture
            .repositories
            .export_network(built.network_id, &bundle),
        Err(BundleError::Directory(RepositoryDirectoryError::Exists(_)))
    ));
    fs::remove_dir(&bundle).unwrap();

    // An export dropped before it finishes.
    drop(
        fixture
            .repositories
            .export_network(built.network_id, &bundle)
            .unwrap(),
    );
    assert!(!bundle.exists());

    // Content the source lacks: the head reaches it, so the export fails closed.
    let empty = tempfile::tempdir().unwrap();
    let lacking = ContentStore::new(empty.path());
    let error = fixture
        .repositories
        .export_network(built.network_id, &bundle)
        .unwrap()
        .finish(&lacking)
        .await
        .unwrap_err();
    assert!(matches!(error, BundleError::MissingContent(id) if built.contents.contains(&id)));
    assert!(!bundle.exists());
    assert_eq!(names(fixture.root()), ["repos"]);

    // And the source still exports afterwards.
    fixture
        .repositories
        .export_network(built.network_id, &bundle)
        .unwrap()
        .finish(&source)
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn finishing_an_export_refuses_a_redirected_stage_before_writing() {
    let built = built().await;
    let fixture = &built.fixture;
    let bundle = fixture.root().join("bundle");
    let export = fixture
        .repositories
        .export_network(built.network_id, &bundle)
        .unwrap();
    let stage = export_stage(fixture.root(), "bundle");
    let moved = fixture.root().join("original-stage");
    fs::rename(&stage, &moved).unwrap();
    let replacement = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(replacement.path(), &stage).unwrap();

    let error = export
        .finish(&fixture.content.content_store())
        .await
        .unwrap_err();
    assert_eq!(
        fs::read_dir(replacement.path()).unwrap().count(),
        0,
        "wrote to replacement: {error}"
    );
    assert!(!bundle.exists());
    assert!(stage.is_symlink());
    assert!(moved.is_dir());
}

#[cfg(unix)]
fn export_stage(root: &Path, name: &str) -> std::path::PathBuf {
    let prefix = format!(".{name}.wheat-stage-");
    fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&prefix)
        })
        .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn finishing_an_export_refuses_a_replaced_structure_even_with_identical_bytes() {
    let built = built().await;
    let fixture = &built.fixture;
    let bundle = fixture.root().join("bundle");
    let other = fixture.root().join("other");
    let export = fixture
        .repositories
        .export_network(built.network_id, &bundle)
        .unwrap();
    let replacement = fixture
        .repositories
        .export_network(built.network_id, &other)
        .unwrap();
    assert_eq!(export.files(), replacement.files());

    let stage = export_stage(fixture.root(), "bundle");
    let other_stage = export_stage(fixture.root(), "other");
    let original = fixture.root().join("original-structure");
    fs::rename(stage.join("structure"), &original).unwrap();
    fs::rename(other_stage.join("structure"), stage.join("structure")).unwrap();

    let result = export.finish(&fixture.content.content_store()).await;
    assert!(
        result.is_err(),
        "accepted a replacement structure: {result:?}"
    );
    assert!(!bundle.exists());
    assert!(
        !stage.exists(),
        "failed export left its private stage behind"
    );
    assert!(original.is_dir());
    drop(replacement);
}
