use std::{fs, path::Path};

use crate::{
    Durability, ObjectStoreError, RepositoryDirectory,
    repository_directory::RepositoryDirectoryError,
};

use super::{super::PackedCatalog, ACTIVE_FILE, CATALOG_LOCK_FILE, LOCATOR_FILE, PACKED};

fn locator(source: &RepositoryDirectory) -> Vec<u8> {
    fs::read(source.storage().join(PACKED).join(LOCATOR_FILE)).unwrap()
}

fn rejected(source: &RepositoryDirectory, target: &RepositoryDirectory, reason: &str) {
    let result = source.copy_to(target);
    assert!(
        matches!(
            result,
            Err(RepositoryDirectoryError::Store(ObjectStoreError::Integrity(ref detail)))
                if detail.contains(reason
            )
        ),
        "unexpected copy outcome: {result:?}"
    );
    assert!(!target.root().exists());
}

#[tokio::test]
async fn copy_refuses_an_already_sealed_active_log_without_recovery() {
    let parent = tempfile::tempdir().unwrap();
    let source = RepositoryDirectory::new(parent.path().join("source"));
    let target = RepositoryDirectory::new(parent.path().join("target"));
    source.create_empty("main").await.unwrap();
    let active = source.storage().join(PACKED).join(ACTIVE_FILE);
    let store = source.open_store().unwrap();
    let content = store.content_store();
    content
        .put(b"the interrupted seal retained this log")
        .unwrap();
    let before_seal = fs::read(&active).unwrap();
    drop(content);
    store.close().unwrap();
    let mut catalog =
        PackedCatalog::open(source.storage().join(PACKED), Durability::Durable).unwrap();
    catalog.seal_active().unwrap();
    catalog.close().unwrap();
    let after_seal = fs::read(&active).unwrap();
    assert_ne!(before_seal, after_seal);

    // The copied physical catalog is newer than the active retirement. This is
    // the exact state of an interrupted seal, not a malformed active frame.
    fs::write(&active, &before_seal).unwrap();
    let locator_before = locator(&source);
    rejected(&source, &target, "copied active log is already sealed");
    assert_eq!(fs::read(&active).unwrap(), before_seal);
    assert_eq!(locator(&source), locator_before);

    fs::write(&active, &after_seal).unwrap();
    source.copy_to(&target).unwrap();
    let copied_catalog = target.storage().join(PACKED);
    assert_eq!(
        fs::read(copied_catalog.join(ACTIVE_FILE)).unwrap(),
        after_seal
    );
    // The source lock is not copied. Reconstruction must leave a lock that
    // survives installation so this existing-only writer can open the copy.
    assert!(copied_catalog.join(CATALOG_LOCK_FILE).is_file());
    target.open_store().unwrap().close().unwrap();
}

#[tokio::test]
async fn copy_cannot_treat_a_misspelled_loose_root_as_opaque_payload() {
    let parent = tempfile::tempdir().unwrap();
    let source = RepositoryDirectory::new(parent.path().join("source"));
    let target = RepositoryDirectory::new(parent.path().join("target"));
    source.create_empty("main").await.unwrap();
    let store = source.open_store().unwrap();
    let content = store.content_store();
    let id = content.put(&vec![0_u8; 3 << 20]).unwrap().to_string();
    drop(content);
    store.close().unwrap();
    let root = source.storage().join("loose-content");
    let other_root = source.storage().join("LOOSE-CONTENT");
    let tmp = source.storage().join("temporary-name-for-case-change");
    let leaf = Path::new(&id[..2]).join(&id[2..]);
    let bytes = fs::read(root.join(&leaf)).unwrap();
    let locator_before = locator(&source);
    fs::rename(&root, &tmp).unwrap();
    fs::rename(&tmp, &other_root).unwrap();
    let error = source.copy_to(&target).unwrap_err();
    assert!(
        matches!(
            &error,
            RepositoryDirectoryError::Store(ObjectStoreError::Io(source))
                if source.to_string().contains("noncanonical copied directory name")
        ),
        "{error:?}"
    );
    assert!(!target.root().exists());
    assert_eq!(fs::read(other_root.join(&leaf)).unwrap(), bytes);
    assert_eq!(locator(&source), locator_before);

    fs::rename(&other_root, &tmp).unwrap();
    fs::rename(&tmp, &root).unwrap();
    source.copy_to(&target).unwrap();
    assert_eq!(
        fs::read(target.storage().join("loose-content").join(leaf)).unwrap(),
        bytes
    );
}
