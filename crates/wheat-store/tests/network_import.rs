//! Importing a network from a bundle, and adopting a standalone repository.

use crate::network_support;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use network_support::{Built, Fixture, built, names as listing, publish_change};
use uuid::Uuid;
use wheat_core::{ContentId, Repository, RepositoryLocationRecord, Tree, encode_bundle_manifest};
use wheat_store::{
    BundleError, ImportError, ImportLimits, PublicationStore, RepositoriesDirectoryError,
    RepositoryDirectory, RepositoryReader, bundle_structure_directory, read_bundle_manifest,
};

/// `built()`'s network exported to a bundle in its fixture, with the names an import
/// gives its repositories.
async fn exported() -> (Built, PathBuf, Vec<(Uuid, String)>) {
    let built = built().await;
    let bundle = built.fixture.root().join("bundle");
    built
        .fixture
        .repositories
        .export_network(built.network_id, &bundle)
        .unwrap()
        .finish(&built.fixture.content.content_store())
        .await
        .unwrap();
    let names = built
        .repositories
        .iter()
        .zip(["carol/one", "dave/two"])
        .map(|(repository, name)| (*repository, name.to_owned()))
        .collect();
    (built, bundle, names)
}

/// Whether `target` holds an imported `built`: its heads, names and content, and the
/// network validates against `target`'s content.
async fn assert_holds(target: &Fixture, built: &Built, names: &[(Uuid, String)]) {
    let network = target.repositories.network(built.network_id);
    assert_eq!(network.repositories().unwrap(), built.repositories);
    for ((repository, name), head) in names.iter().zip(&built.heads) {
        assert_eq!(
            target.repositories.locate(name).unwrap(),
            Some(RepositoryLocationRecord {
                network: built.network_id,
                repository: *repository,
            })
        );
        assert_eq!(network.publications(*repository).read().unwrap(), *head);
    }
    let content = target.content.content_store();
    for id in &built.contents {
        assert_eq!(
            content.get(*id).unwrap(),
            built.fixture.content.content_store().get(*id).unwrap()
        );
    }
    let pool = network.open_store().unwrap();
    let reader = RepositoryReader::new(&pool, &content);
    for head in &built.heads {
        let state = reader.envelope(head.envelope).await.unwrap().state;
        reader.validate_complete(state).await.unwrap();
    }
    pool.close().unwrap();
}

#[tokio::test]
async fn an_imported_network_keeps_its_ids_heads_and_content() {
    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    let before = snapshot(&bundle);

    let imported = target
        .repositories
        .import_network(&bundle, &names, &target.content.content_store())
        .await
        .unwrap();

    assert_eq!(imported.network, built.network_id);
    assert!(!imported.resumed);
    assert_eq!(
        imported
            .repositories
            .iter()
            .map(|(name, placed)| (name.as_str(), placed.head))
            .collect::<Vec<_>>(),
        ["carol/one", "dave/two"]
            .into_iter()
            .zip(built.heads.iter().copied())
            .collect::<Vec<_>>()
    );
    assert_holds(&target, &built, &names).await;
    // Even on writable media, import must not create locks, update indexes,
    // rewrite authority, or remove source entries.
    assert_eq!(before, snapshot(&bundle));
    assert_eq!(names_of(&target), ["carol", "dave"]);
    assert_eq!(
        fs::read_dir(target.repositories.root().join("networks"))
            .unwrap()
            .count(),
        1
    );
}

/// A blob over the chunking threshold is copied into the bundle and out of it a chunk
/// at a time, and validated where it lands.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_blob_moves_through_a_bundle_as_chunks() {
    let mut source = Fixture::new();
    let placed = source
        .repositories
        .create_empty("alice/long", "main")
        .await
        .unwrap();
    let network = source.repositories.network(placed.location.network);
    let long = (0..wheat_core::CHUNKED_CONTENT_THRESHOLD as usize + (3 << 20))
        .map(|index| (index % 251) as u8 ^ (index >> 20) as u8)
        .collect::<Vec<_>>();
    let id = ContentId::of(&long);
    let base = source.base;
    source
        .add(
            &network,
            placed.location.repository,
            base,
            "long.bin",
            &long,
        )
        .await;
    let bundle = source.root().join("bundle");
    let manifest = source
        .repositories
        .export_network(placed.location.network, &bundle)
        .unwrap()
        .finish(&source.content.content_store())
        .await
        .unwrap();
    assert_eq!(manifest.content_count, 1);
    assert_eq!(manifest.content_bytes, long.len() as u64);
    let loose = wheat_store::bundle_content_directory(&bundle).join("loose-content");
    let hex = id.to_string();
    assert!(loose.join(&hex[..2]).join(&hex[2..]).is_file());
    let before = snapshot(&bundle);

    let target = Fixture::new();
    let names = [(placed.location.repository, "carol/long".to_owned())];
    target
        .repositories
        .import_network(&bundle, &names, &target.content.content_store())
        .await
        .unwrap();
    let content = target.content.content_store();
    assert!(content.chunk_manifest(id).unwrap().is_some());
    assert!(content.get(id).unwrap() == long);
    assert_eq!(before, snapshot(&bundle));
}

#[tokio::test]
async fn a_bundle_can_mix_compressed_packed_and_loose_records() {
    let mut source = Fixture::new();
    let placed = source
        .repositories
        .create_empty("alice/mixed", "main")
        .await
        .unwrap();
    let network = source.repositories.network(placed.location.network);
    let packed = vec![b'p'; 32 << 10];
    let loose = vec![b'l'; 256 << 10];
    let base = source.base;
    let view = source
        .add(
            &network,
            placed.location.repository,
            base,
            "packed",
            &packed,
        )
        .await;
    source
        .add(&network, placed.location.repository, view, "loose", &loose)
        .await;
    let bundle = source.root().join("bundle");
    source
        .repositories
        .export_network(placed.location.network, &bundle)
        .unwrap()
        .finish(&source.content.content_store())
        .await
        .unwrap();
    let before = snapshot(&bundle);
    let target = Fixture::new();
    let content = target.content.content_store();
    let names = [(placed.location.repository, "carol/mixed".to_owned())];
    target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap();
    assert_eq!(content.get(ContentId::of(&packed)).unwrap(), packed);
    assert_eq!(content.get(ContentId::of(&loose)).unwrap(), loose);
    assert_eq!(before, snapshot(&bundle));
}

// Include directory entries and modification times as well as leaf bytes. Read
// access times are intentionally omitted, since the filesystem may advance them.
#[derive(Debug, Eq, PartialEq)]
enum SourceEntry {
    Directory(SystemTime),
    File(SystemTime, [u8; 32]),
    Symlink(PathBuf),
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, SourceEntry> {
    fn walk(root: &Path, directory: &Path, entries: &mut BTreeMap<PathBuf, SourceEntry>) {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let metadata = entry.metadata().unwrap();
            let kind = if metadata.is_symlink() {
                SourceEntry::Symlink(fs::read_link(&path).unwrap())
            } else if metadata.is_dir() {
                walk(root, &path, entries);
                SourceEntry::Directory(metadata.modified().unwrap())
            } else {
                SourceEntry::File(
                    metadata.modified().unwrap(),
                    *blake3::hash(&fs::read(&path).unwrap()).as_bytes(),
                )
            };
            entries.insert(path.strip_prefix(root).unwrap().to_path_buf(), kind);
        }
    }
    let mut entries = BTreeMap::from([(
        PathBuf::new(),
        SourceEntry::Directory(root.metadata().unwrap().modified().unwrap()),
    )]);
    walk(root, root, &mut entries);
    entries
}

fn names_of(target: &Fixture) -> Vec<String> {
    listing(&target.repositories.root().join("names"))
}

#[tokio::test]
async fn import_publication_excludes_name_mutations_but_not_lookups() {
    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    let repositories = &target.repositories;
    let content = target.content.content_store();
    repositories
        .create_empty("existing/root", "main")
        .await
        .unwrap();
    let gate = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(repositories.root().join(".wheat-name-mutations.lock"))
        .unwrap();

    gate.try_lock_shared().unwrap();
    repositories
        .create_empty("existing/other", "main")
        .await
        .unwrap();
    let error = repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("retry the import"), "{error}");
    for id in built.contents {
        assert!(
            content.get(id).is_ok(),
            "content must be transferred before acquiring the gate"
        );
    }
    assert!(repositories.locate(&names[0].1).unwrap().is_none());
    assert!(!repositories.network(built.network_id).root().exists());
    drop(gate);
    repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap();

    let gate = fs::File::options()
        .read(true)
        .write(true)
        .open(repositories.root().join(".wheat-name-mutations.lock"))
        .unwrap();
    gate.try_lock().unwrap();
    assert!(repositories.locate("existing/root").unwrap().is_some());
    for error in [
        repositories
            .create_empty("new/root", "main")
            .await
            .unwrap_err(),
        repositories.fork("existing/root", "new/root").unwrap_err(),
        repositories.delete("existing/root").unwrap_err(),
    ] {
        assert!(error.to_string().contains("import in progress"), "{error}");
    }
    drop(gate);
    repositories.delete("existing/root").unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn import_reclaims_only_marked_stages_of_its_network() {
    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    let stages = target
        .repositories
        .root()
        .join(".wheat-imports")
        .join(built.network_id.simple().to_string());
    let crashed = stages.join(format!(
        ".{}.wheat-stage-crashed.tmp",
        built.network_id.simple()
    ));
    let unknown = stages.join(format!(
        ".{}.wheat-stage-unknown.tmp",
        built.network_id.simple()
    ));
    let other = stages.join(format!(
        ".{}.wheat-stage-other.tmp",
        Uuid::new_v4().simple()
    ));
    for path in [&crashed, &unknown, &other] {
        fs::create_dir_all(path).unwrap();
    }
    for path in [&crashed, &other] {
        fs::write(path.join("stage.marker"), b"wheat-repository-stage-v1\n").unwrap();
    }
    let lock_path = stages.join(format!(".{}.wheat.lock", built.network_id.simple()));
    let lock = fs::File::create(&lock_path).unwrap();
    lock.try_lock().unwrap();
    let content = target.content.content_store();
    let error = target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("import in progress"), "{error}");
    assert!(crashed.is_dir());
    drop(lock);

    target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap();
    assert!(!crashed.exists());
    assert!(unknown.is_dir());
    assert!(other.is_dir());
    assert_holds(&target, &built, &names).await;
}

#[cfg(unix)]
#[tokio::test]
async fn import_rejects_names_whose_lock_paths_alias() {
    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    let first = target
        .repositories
        .root()
        .join("names/carol/.one.wheat.lock");
    let second = target
        .repositories
        .root()
        .join("names/dave/.two.wheat.lock");
    // Aliased inodes model a case-insensitive filesystem even on Linux.
    for lock in [&first, &second] {
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
    }
    fs::File::create(&first).unwrap();
    fs::hard_link(&first, &second).unwrap();
    let error = target
        .repositories
        .import_network(&bundle, &names, &target.content.content_store())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ImportError::AliasedName(name) if name == &names[0].1),
        "{error:?}"
    );
    assert!(first.is_file());
    assert!(second.is_file());
    assert!(
        !target
            .repositories
            .network(built.network_id)
            .root()
            .exists()
    );
    for (_, name) in &names {
        assert!(target.repositories.locate(name).unwrap().is_none());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn many_import_targets_fit_under_a_low_descriptor_limit() {
    let source = Fixture::new();
    let first = source
        .repositories
        .create_empty("alice/root", "main")
        .await
        .unwrap();
    let mut names = vec![(first.location.repository, "target/root".to_owned())];
    for index in 0..128 {
        let fork = source
            .repositories
            .fork("alice/root", &format!("alice/fork-{index:03}"))
            .unwrap();
        names.push((fork.location.repository, format!("target/fork-{index:03}")));
    }
    let bundle = source.root().join("bundle");
    source
        .repositories
        .export_network(first.location.network, &bundle)
        .unwrap()
        .finish(&source.content.content_store())
        .await
        .unwrap();
    let target = Fixture::new();
    let content = target.content.content_store();

    // Nextest runs this test alone in its process. Lower just the soft limit;
    // the hard limit is unchanged and is used to restore it after the import.
    let mut original = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: Both pointers refer to live rlimit values.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
        0
    );
    let low = libc::rlimit {
        rlim_cur: 64,
        ..original
    };
    // SAFETY: `low` is valid for the duration of the call.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);
    let imported = target
        .repositories
        .import_network(&bundle, &names, &content)
        .await;
    // SAFETY: `original` is valid and still has the unchanged hard limit.
    assert_eq!(
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &original) },
        0
    );

    assert_eq!(imported.unwrap().repositories.len(), names.len());
    for (repository, name) in names {
        assert_eq!(
            target.repositories.locate(&name).unwrap(),
            Some(RepositoryLocationRecord {
                network: first.location.network,
                repository,
            })
        );
    }
}

#[tokio::test]
async fn small_batches_and_content_already_there_import_the_same() {
    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    // One blob is already in the target, as an earlier network could have put it.
    target.content.content_store().put(b"shared a").unwrap();

    target
        .repositories
        .import_network_with(
            &bundle,
            &names,
            &target.content.content_store(),
            ImportLimits {
                batch_bytes: 1,
                batch_blobs: 2,
            },
        )
        .await
        .unwrap();

    assert_holds(&target, &built, &names).await;
}

#[tokio::test]
async fn an_import_that_stopped_before_the_names_is_finished_by_the_next() {
    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    let content = target.content.content_store();
    target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap();
    // A crash after the network was installed leaves it without names.
    fs::remove_dir_all(target.repositories.root().join("names")).unwrap();
    assert_eq!(target.repositories.locate("carol/one").unwrap(), None);

    let again = target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap();

    assert!(again.resumed);
    assert_holds(&target, &built, &names).await;
    // And once it is all there, importing it again changes nothing.
    assert!(
        target
            .repositories
            .import_network(&bundle, &names, &content)
            .await
            .unwrap()
            .resumed
    );
}

#[tokio::test]
async fn a_network_named_otherwise_is_not_named_twice() {
    let (_built, bundle, names) = exported().await;
    let target = Fixture::new();
    let content = target.content.content_store();
    target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap();
    let renamed = names
        .iter()
        .map(|(repository, name)| (*repository, format!("{name}-again")))
        .collect::<Vec<_>>();

    let error = target
        .repositories
        .import_network(&bundle, &renamed, &content)
        .await
        .unwrap_err();

    assert!(matches!(error, ImportError::NamedElsewhere(_)), "{error:?}");
    assert_eq!(target.repositories.locate("carol/one-again").unwrap(), None);
}

#[tokio::test]
async fn names_that_do_not_fit_the_bundle_are_refused_before_anything_is_written() {
    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    let content = target.content.content_store();
    let import = |names: Vec<(Uuid, String)>| {
        let target = &target;
        let bundle = &bundle;
        let content = &content;
        async move {
            target
                .repositories
                .import_network(bundle, &names, content)
                .await
                .unwrap_err()
        }
    };

    assert!(matches!(
        import(vec![names[0].clone()]).await,
        ImportError::Unnamed(repository) if repository == names[1].0
    ));
    assert!(matches!(
        import(vec![
            names[0].clone(),
            names[1].clone(),
            (Uuid::from_u128(1), "x/y".into())
        ])
        .await,
        ImportError::UnknownRepository(_)
    ));
    assert!(matches!(
        import(vec![names[0].clone(), (names[1].0, names[0].1.clone())]).await,
        ImportError::DuplicateName(_)
    ));
    assert!(matches!(
        import(vec![names[0].clone(), (names[1].0, "no-slash".into())]).await,
        ImportError::Repositories(RepositoriesDirectoryError::InvalidName(_))
    ));

    // A name that is taken.
    target
        .repositories
        .create_empty("dave/two", "main")
        .await
        .unwrap();
    assert!(matches!(
        import(names.clone()).await,
        ImportError::Repositories(RepositoriesDirectoryError::Exists(name)) if name == "dave/two"
    ));

    assert!(
        !target
            .repositories
            .network(built.network_id)
            .root()
            .exists()
    );
    assert_eq!(target.repositories.locate("carol/one").unwrap(), None);
    // Nothing is left beside the names either.
    assert_eq!(
        listing(&target.repositories.root().join("names/carol")),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn a_bundle_with_no_repositories_is_refused() {
    let (_built, bundle, _) = exported().await;
    let target = Fixture::new();
    let mut manifest = read_bundle_manifest(&bundle).unwrap();
    manifest.repositories.clear();
    manifest
        .files
        .retain(|file| !file.path.starts_with("heads/"));
    fs::write(
        bundle.join("bundle.manifest"),
        encode_bundle_manifest(&manifest).unwrap(),
    )
    .unwrap();
    let error = target
        .repositories
        .import_network(&bundle, &[], &target.content.content_store())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("no repositories to import"),
        "{error}"
    );
    assert!(!target.repositories.root().join("networks").exists());
}

#[tokio::test]
async fn a_damaged_bundle_is_refused_and_leaves_nothing() {
    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    let content = target.content.content_store();
    let placed = || {
        target
            .repositories
            .network(built.network_id)
            .root()
            .exists()
            || target.repositories.locate("carol/one").unwrap().is_some()
    };

    // A structure file changed.
    let manifest = read_bundle_manifest(&bundle).unwrap();
    let damaged = bundle_structure_directory(&bundle).join(&manifest.files[0].path);
    let original = fs::read(&damaged).unwrap();
    let mut bytes = original.clone();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&damaged, bytes).unwrap();
    let error = target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap_err();
    assert!(
        matches!(error, ImportError::Bundle(BundleError::Mismatch(_))),
        "{error:?}"
    );
    assert!(!placed());
    fs::write(&damaged, original).unwrap();

    // A path that leaves the network.
    for path in [
        "../escape",
        "storage/../../escape",
        "/etc/passwd",
        "heads/x/repository.head",
        "other",
    ] {
        let mut forged = manifest.clone();
        forged.files[0].path = path.to_owned();
        fs::write(
            bundle.join("bundle.manifest"),
            encode_bundle_manifest(&forged).unwrap(),
        )
        .unwrap();
        let error = target
            .repositories
            .import_network(&bundle, &names, &content)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ImportError::InvalidPath(_)),
            "{path}: {error:?}"
        );
    }
    fs::write(
        bundle.join("bundle.manifest"),
        encode_bundle_manifest(&manifest).unwrap(),
    )
    .unwrap();
    assert!(!placed());

    // The content store lacks its authority. Never initialize an empty one in
    // place of the missing store and never publish the network.
    fs::remove_dir_all(bundle.join("content")).unwrap();
    let before = snapshot(&bundle);
    let error = target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap_err();
    assert!(
        matches!(error, ImportError::Bundle(BundleError::MissingContent(id)) if built.contents.contains(&id)),
        "{error:?}"
    );
    assert_eq!(before, snapshot(&bundle));
    assert!(!placed());
    assert_eq!(
        listing(&target.repositories.root().join("names/carol")),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn refuses_corrupt_or_unfinished_bundle_content_authority_without_recovery() {
    use std::io::Write as _;

    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    let content = target.content.content_store();
    let packed = wheat_store::bundle_content_directory(&bundle).join("packed");
    let active = packed.join("active.segment");
    let head = packed.join("catalog.head");
    let snapshot_path = fs::read_dir(packed.join("catalog"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let segment = fs::read_dir(packed.join("segments"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    for (path, append, remove) in [
        (&active, true, false),
        (&head, false, true),
        (&snapshot_path, true, false),
        (&segment, false, false),
    ] {
        let original = fs::read(path).unwrap();
        if remove {
            fs::remove_file(path).unwrap();
        } else if append {
            fs::OpenOptions::new()
                .append(true)
                .open(path)
                .unwrap()
                .write_all(b"interrupted")
                .unwrap();
        } else {
            let mut corrupt = original.clone();
            corrupt[16] ^= 1;
            fs::write(path, corrupt).unwrap();
        }
        let before = snapshot(&bundle);
        let error = target
            .repositories
            .import_network(&bundle, &names, &content)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ImportError::Objects(_)),
            "{}: {error:?}",
            path.display()
        );
        assert_eq!(before, snapshot(&bundle));
        assert!(
            !target
                .repositories
                .network(built.network_id)
                .root()
                .exists()
        );
        for (_, name) in &names {
            assert!(target.repositories.locate(name).unwrap().is_none());
        }
        fs::write(path, original).unwrap();
    }
    target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_bundle_symlinks_even_to_unchanged_source_bytes() {
    use std::os::unix::fs::symlink;

    let (built, bundle, names) = exported().await;
    let target = Fixture::new();
    let manifest = read_bundle_manifest(&bundle).unwrap();
    let content = wheat_store::bundle_content_directory(&bundle);
    let packed = content.join("packed");
    let segment = fs::read_dir(packed.join("segments"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let moved = built.fixture.root().join("moved");
    for entry in [
        bundle.clone(),
        bundle.join("bundle.manifest"),
        bundle.join("content.list"),
        bundle.join("content.list/000000"),
        bundle_structure_directory(&bundle).join(&manifest.files[0].path),
        content,
        packed.join("active.segment"),
        packed.join("catalog.head"),
        packed.join("segments"),
        segment,
    ] {
        fs::rename(&entry, &moved).unwrap();
        symlink(&moved, &entry).unwrap();
        // Snapshot both trees when the displaced entry is a directory; a leaf
        // symlink's target is separately compared as bytes.
        let before = snapshot(built.fixture.root());
        let result = target
            .repositories
            .import_network(&bundle, &names, &target.content.content_store())
            .await;
        assert!(result.is_err(), "followed {}", entry.display());
        assert_eq!(before, snapshot(built.fixture.root()));
        assert!(
            !target
                .repositories
                .network(built.network_id)
                .root()
                .exists()
        );
        fs::remove_file(&entry).unwrap();
        fs::rename(&moved, &entry).unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_bundle_fifos_and_oversized_metadata() {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _},
    };

    let (_built, bundle, names) = exported().await;
    let target = Fixture::new();
    let content = target.content.content_store();
    let pack = wheat_store::bundle_content_directory(&bundle).join("packed");
    for leaf in [
        pack.join("catalog.head"),
        bundle.join("content.list/000000"),
        bundle.join("bundle.manifest"),
    ] {
        let original = fs::read(&leaf).unwrap();
        fs::remove_file(&leaf).unwrap();
        let name = CString::new(leaf.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is NUL-terminated and lives throughout the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let result = target
            .repositories
            .import_network(&bundle, &names, &content)
            .await;
        assert!(result.is_err(), "opened FIFO {}", leaf.display());
        assert!(fs::symlink_metadata(&leaf).unwrap().file_type().is_fifo());
        fs::remove_file(&leaf).unwrap();

        let sparse = fs::File::create_new(&leaf).unwrap();
        sparse.set_len(1 << 30).unwrap();
        let error = target
            .repositories
            .import_network(&bundle, &names, &content)
            .await
            .unwrap_err();
        let inner = match error {
            ImportError::Objects(wheat_store::ObjectStoreError::Io(error))
            | ImportError::Bundle(BundleError::Io(error)) => error,
            error => panic!("unexpected error for {}: {error:?}", leaf.display()),
        };
        assert_eq!(inner.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            inner.to_string().contains("size limit") || inner.to_string().contains("too large"),
            "{}: {inner:?}",
            leaf.display()
        );
        assert_eq!(sparse.metadata().unwrap().len(), 1 << 30);
        fs::write(leaf, original).unwrap();
    }
    target
        .repositories
        .import_network(&bundle, &names, &content)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_adopted_repository_gets_a_network_of_its_own() {
    let source = tempfile::tempdir().unwrap();
    let directory = RepositoryDirectory::new(source.path().join("repo"));
    let head = directory.create_empty("main").await.unwrap();
    // Content goes to the repository's own store, as `wheat import` leaves it.
    let pool = directory.open_store().unwrap();
    let own = pool.content_store();
    let base = Repository::new(Tree::new()).base_view().id;
    publish_change(
        &pool,
        &own,
        &directory.publications(),
        base,
        base,
        1,
        "a",
        b"adopted a",
    )
    .await;
    publish_change(
        &pool,
        &own,
        &directory.publications(),
        base,
        base,
        2,
        "b",
        b"adopted b",
    )
    .await;
    drop(own);
    pool.close().unwrap();
    let head_before = directory.publications().read().unwrap();
    assert_ne!(head_before, head);

    let target = Fixture::new();
    let content = target.content.content_store();
    let placed = target
        .repositories
        .adopt_repository(&directory, "erin/adopted", &content)
        .await
        .unwrap();

    assert_eq!(placed.head, head_before);
    assert_eq!(
        target.repositories.locate("erin/adopted").unwrap(),
        Some(placed.location)
    );
    let network = target.repositories.network(placed.location.network);
    assert_eq!(
        network.repositories().unwrap(),
        [placed.location.repository]
    );
    assert_eq!(
        network
            .publications(placed.location.repository)
            .read()
            .unwrap(),
        head_before
    );
    assert_eq!(
        content.get(ContentId::of(b"adopted a")).unwrap(),
        b"adopted a"
    );
    assert_eq!(
        content.get(ContentId::of(b"adopted b")).unwrap(),
        b"adopted b"
    );
    let pool = network.open_store().unwrap();
    let reader = RepositoryReader::new(&pool, &content);
    let state = reader.envelope(head_before.envelope).await.unwrap().state;
    reader.validate_complete(state).await.unwrap();
    pool.close().unwrap();

    // The same directory adopted again is another network.
    let second = target
        .repositories
        .adopt_repository(&directory, "erin/again", &content)
        .await
        .unwrap();
    assert_ne!(second.location.network, placed.location.network);
    // A name that is taken refuses it.
    assert!(matches!(
        target
            .repositories
            .adopt_repository(&directory, "erin/again", &content)
            .await,
        Err(ImportError::Repositories(
            RepositoriesDirectoryError::Exists(_)
        ))
    ));
    // And something that is not a repository is not adopted.
    assert!(matches!(
        target
            .repositories
            .adopt_repository(
                &RepositoryDirectory::new(source.path().join("none")),
                "erin/none",
                &content
            )
            .await,
        Err(ImportError::Directory(_))
    ));
}
#[tokio::test]
async fn import_rejects_an_overdeep_bundle_path_before_copying() {
    use wheat_core::BundleFileRecord;
    let (_built, bundle, names) = exported().await;
    let mut manifest = read_bundle_manifest(&bundle).unwrap();
    let deep = format!("storage/{}file", "d/".repeat(15));
    manifest.files.push(BundleFileRecord {
        path: deep.clone(),
        length: 0,
        digest: [0; 32],
    });
    manifest.files.sort_by(|a, b| a.path.cmp(&b.path));
    fs::write(
        bundle.join("bundle.manifest"),
        encode_bundle_manifest(&manifest).unwrap(),
    )
    .unwrap();
    let target = Fixture::new();
    let error = target
        .repositories
        .import_network(&bundle, &names, &target.content.content_store())
        .await
        .unwrap_err();
    assert!(matches!(error, ImportError::InvalidPath(path) if path == deep));
}
#[cfg(unix)]
#[tokio::test]
async fn deep_wide_export_and_import_fit_under_a_low_descriptor_limit() {
    let source = Fixture::new();
    let first = source
        .repositories
        .create_empty("alice/root", "main")
        .await
        .unwrap();
    let source_network = source.repositories.network(first.location.network);
    // A bundle adds `structure/` above storage. Keep the deepest directory at
    // the supported 16-directory stage limit. Count stage descriptors separately in the walker test.
    let relative = std::path::Path::new("storage")
        .join("d/".repeat(14))
        .join("extra");
    let extra = source_network.root().join(&relative);
    let deepest = extra.parent().unwrap();
    fs::create_dir_all(deepest).unwrap();
    fs::write(&extra, b"unknown store state survives").unwrap();
    // Deep siblings exercise parent reuse, and many shallow directories ensure
    // the cursor cannot retain one descriptor for every directory it has visited.
    const SIBLINGS: usize = 512;
    const SUBTREES: usize = 96;
    for index in 0..SIBLINGS {
        fs::write(
            deepest.join(format!("extra-{index:03}")),
            index.to_le_bytes(),
        )
        .unwrap();
    }
    for index in 0..SUBTREES {
        let subtree = source_network.storage().join(format!("subtree-{index:03}"));
        fs::create_dir(&subtree).unwrap();
        fs::write(subtree.join("value"), index.to_le_bytes()).unwrap();
    }
    let bundle = source.root().join("bundle");
    let target = Fixture::new();
    let names = [(first.location.repository, "target/root".to_owned())];

    // Nextest isolates this test's process. Keep the lowered limit in effect
    // during listing, stripping store leftovers, macOS stage sync, and install.
    let mut original = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointers refer to rlimit values that live throughout the calls.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
        0
    );
    // Both fixture stores keep a catalog and SQLite connection open, so the
    // process carries more handles than the stage walk itself. A 64-fd limit is
    // still well below normal; the walker test measures its exact contribution.
    let low = libc::rlimit {
        rlim_cur: 64.min(original.rlim_cur),
        ..original
    };
    // SAFETY: `low` is valid and preserves the hard limit.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);
    let result = async {
        let mut manifest = source
            .repositories
            .export_network(first.location.network, &bundle)?
            .finish(&source.content.content_store())
            .await?;
        // Import must still accept an unordered manifest. Alternate entries
        // from opposite ends of the sorted export to interleave subtrees.
        let mut ordered = std::mem::take(&mut manifest.files).into_iter();
        while let Some(first) = ordered.next() {
            manifest.files.push(first);
            manifest.files.extend(ordered.next_back());
        }
        fs::write(
            bundle.join("bundle.manifest"),
            encode_bundle_manifest(&manifest).unwrap(),
        )?;
        target
            .repositories
            .import_network(&bundle, &names, &target.content.content_store())
            .await?;
        Ok::<_, ImportError>(())
    }
    .await;
    // SAFETY: `original` is valid and the hard limit did not change.
    assert_eq!(
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &original) },
        0
    );
    result.expect("export, staged sync and import under 64 descriptors");
    let imported = target.repositories.network(first.location.network);
    let extra = imported.root().join(relative);
    assert_eq!(fs::read(&extra).unwrap(), b"unknown store state survives");
    for index in 0..SIBLINGS {
        assert_eq!(
            fs::read(extra.parent().unwrap().join(format!("extra-{index:03}"))).unwrap(),
            index.to_le_bytes(),
        );
    }
    for index in 0..SUBTREES {
        assert_eq!(
            fs::read(imported.storage().join(format!("subtree-{index:03}/value"))).unwrap(),
            index.to_le_bytes(),
        );
    }
}
