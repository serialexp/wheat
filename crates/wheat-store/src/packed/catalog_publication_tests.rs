use super::*;

#[test]
fn returned_error_after_head_rename_preserves_recovery_evidence() {
    use crate::publication_fault::{capture, capture_named};

    fn run(fail_at: Option<usize>) -> Vec<&'static str> {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("packed");
        let mut catalog = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        let value = record(b"before failed head barrier");
        catalog.put_records(&[value]).unwrap();
        catalog
            .put_records(&[record(b"second pack for non-noop repack")])
            .unwrap();
        let original = publication_names(&root);
        let (result, sites) = capture(fail_at, || {
            let result = repack(&mut catalog);
            drop(catalog);
            result
        });
        if fail_at.is_some() {
            assert!(result.is_err());
            let staged = publication_names(&root);
            assert!(original.0.iter().all(|name| staged.0.contains(name)));
            assert!(original.1.iter().all(|name| staged.1.contains(name)));
            let session = root.join(SESSION_FILE);
            assert!(
                session.exists(),
                "the returned error dropped the unclean marker"
            );
            // The marker is not durable evidence. Even if it is absent after a
            // power interruption, a failed recovery barrier must leave both
            // generations intact, then another retry can safely retire the old one.
            fs::remove_file(session).unwrap();
            let before_retry = publication_names(&root);
            let (_, retry_sites) = capture_named("catalog.recovery-head-sync", || {
                assert!(PackedCatalog::open(&root, crate::Durability::Durable).is_err());
            });
            assert!(retry_sites.contains(&"catalog.recovery-head-sync"));
            assert_eq!(publication_names(&root), before_retry);
            let mut recovered = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
            assert_value(&mut recovered, value);
        } else {
            result.unwrap();
        }
        sites
    }
    let sites = run(None);
    let post_rename = sites
        .iter()
        .position(|site| *site == "catalog.head-rename-sync")
        .unwrap();
    run(Some(post_rename));
}

#[cfg(target_os = "macos")]
fn bootstrap_evidence(root: &std::path::Path) -> Vec<(std::path::PathBuf, Option<Vec<u8>>)> {
    use std::io::ErrorKind;

    let mut evidence = Vec::new();
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return evidence,
        Err(error) => panic!("inspect failed creation: {error}"),
    };
    for entry in entries {
        let entry = entry.unwrap();
        let name = entry.file_name();
        // SQLite may refresh the derived SHM index while reading committed WAL.
        if name == "catalog-locator.sqlite3-shm" {
            continue;
        }
        let bytes = entry
            .file_type()
            .unwrap()
            .is_file()
            .then(|| fs::read(entry.path()).unwrap());
        // Opening a WAL-mode main for a version query can create an empty
        // WAL. It contains no committed frames; retain every nonempty WAL.
        if name == "catalog-locator.sqlite3-wal" && bytes.as_ref().is_some_and(Vec::is_empty) {
            continue;
        }
        evidence.push((name.into(), bytes));
    }
    evidence.sort_unstable();
    evidence
}

#[cfg(target_os = "macos")]
fn bootstrap_has_admissible_schema(root: &std::path::Path, scratch: &std::path::Path) -> bool {
    use rusqlite::OpenFlags;

    // A failed barrier can leave a readable commit in WAL. Inspect a private
    // clone of main and WAL to see what SQLite committed; never open the real
    // files to classify the fault, because SQLite could change the evidence.
    let main = root.join(LOCATOR_FILE);
    if !main.exists() || root.join("catalog-locator.sqlite3-journal").exists() {
        return false;
    }
    let probe = scratch.join("schema-probe");
    fs::create_dir(&probe).unwrap();
    let copy = probe.join(LOCATOR_FILE);
    fs::copy(main, &copy).unwrap();
    let wal = "catalog-locator.sqlite3-wal";
    if root.join(wal).exists() {
        fs::copy(root.join(wal), probe.join(wal)).unwrap();
    }
    let db = Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    version != 0
}

#[test]
fn fresh_catalog_returned_error_matrix() {
    use crate::{Durability, publication_fault::capture};

    let run = |failure| {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("packed");
        let (result, sites) = capture(failure, || {
            drop(PackedCatalog::create_test(
                &root,
                Durability::Durable,
                DEFAULT_ACTIVE_TARGET_BYTES,
            )?);
            Ok::<_, CatalogError>(())
        });
        if failure.is_none() {
            result.as_ref().unwrap();
        }

        #[cfg(target_os = "macos")]
        if !bootstrap_has_admissible_schema(&root, parent.path()) {
            assert!(
                failure.is_some() && result.is_err(),
                "Init at {failure:?} ({sites:?})"
            );
            let evidence = bootstrap_evidence(&root);
            let reopened = PackedCatalog::open(&root, Durability::Durable);
            assert!(
                matches!(
                    reopened,
                    Err(CatalogError::Corrupt(_) | CatalogError::Database(_))
                ),
                "Init did not refuse incomplete creation at {failure:?} ({sites:?})"
            );
            assert_eq!(bootstrap_evidence(&root), evidence);
            let retry = parent.path().join("retry");
            PackedCatalog::create_test(&retry, Durability::Durable, DEFAULT_ACTIVE_TARGET_BYTES)
                .unwrap()
                .close()
                .unwrap();
            assert_eq!(bootstrap_evidence(&root), evidence);
            return sites;
        }

        // Stock may still rebuild its disposable locator. Strict existing-only
        // recovery may proceed when there is already a WAL-mode locator schema.
        let reopened = PackedCatalog::open(&root, Durability::Durable)
            .unwrap_or_else(|error| panic!("Init at {failure:?} ({sites:?}): {error}"));
        assert_eq!(reopened.test_counts().unwrap().0, 0);
        sites
    };
    let baseline = run(None);
    eprintln!("catalog Init boundaries ({}): {baseline:?}", baseline.len());
    assert!(!baseline.is_empty());
    for (ordinal, site) in baseline.into_iter().enumerate() {
        assert_eq!(run(Some(ordinal))[ordinal], site, "Init at {ordinal}");
    }
}

#[test]
fn catalog_returned_error_matrix() {
    use crate::publication_fault::capture;
    #[derive(Clone, Copy, Debug)]
    enum Scenario {
        Seal,
        Repack,
        Rollback,
        RecoverNew,
    }

    for scenario in [
        Scenario::Seal,
        Scenario::Repack,
        Scenario::Rollback,
        Scenario::RecoverNew,
    ] {
        let run = |failure: Option<usize>| {
            let parent = tempfile::tempdir().unwrap();
            let root = parent.path().join("packed");
            let retained = record(b"retained through every catalog failure");
            let other = record(b"second segment to force a repack");
            let mut catalog =
                PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
            catalog.put_records(&[retained]).unwrap();
            if !matches!(scenario, Scenario::Seal) {
                catalog.put_records(&[other]).unwrap();
            }
            let mut writer = Some(catalog);
            if matches!(scenario, Scenario::Rollback | Scenario::RecoverNew) {
                let mut catalog = writer.take().unwrap();
                catalog.test_set_repack_failpoint(if matches!(scenario, Scenario::Rollback) {
                    RepackFailpoint::AfterIntent
                } else {
                    RepackFailpoint::AfterHead
                });
                assert!(repack(&mut catalog).is_err());
            }
            fs::write(root.join("segments").join("foreign"), b"keep").unwrap();
            let (result, sites) = capture(failure, || -> Result<(), CatalogError> {
                match scenario {
                    Scenario::Rollback | Scenario::RecoverNew => {
                        drop(PackedCatalog::open(&root, crate::Durability::Durable)?);
                    }
                    Scenario::Seal => {
                        writer.take().unwrap().put_records(&[other])?;
                    }
                    Scenario::Repack => {
                        repack(&mut writer.take().unwrap())?;
                    }
                }
                Ok(())
            });
            if let Some(ordinal) = failure {
                assert!(
                    sites.get(ordinal).is_some(),
                    "{scenario:?} missed {ordinal} in {sites:?}"
                );
            } else {
                result.unwrap();
            }
            drop(writer);
            let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable)
                .unwrap_or_else(|error| panic!("{scenario:?} at {failure:?} ({sites:?}): {error}"));
            assert_value(&mut reopened, retained);
            assert_eq!(
                fs::read(root.join("segments").join("foreign")).unwrap(),
                b"keep"
            );
            if matches!(
                scenario,
                Scenario::Repack | Scenario::Rollback | Scenario::RecoverNew
            ) {
                assert_value(&mut reopened, other);
            }
            sites
        };
        let baseline = run(None);
        eprintln!(
            "catalog {scenario:?} boundaries ({}): {baseline:?}",
            baseline.len()
        );
        for (ordinal, site) in baseline.into_iter().enumerate() {
            assert_eq!(
                run(Some(ordinal))[ordinal],
                site,
                "{scenario:?} at {ordinal}"
            );
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn authority_cannot_switch_to_a_coherent_replacement_root() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("root");
    let replacement = scratch.path().join("replacement");
    let displaced = scratch.path().join("displaced");
    let original = record(b"locked original");
    for (path, value) in [
        (&root, original),
        (&replacement, record(b"other authority")),
    ] {
        let mut catalog = PackedCatalog::create_test(path, crate::Durability::Durable, 1).unwrap();
        catalog.put_records(&[value]).unwrap();
    }
    let old_names = publication_names(&root);
    let other_names = publication_names(&replacement);
    let paths = (root.clone(), displaced.clone(), replacement.clone());
    CATALOG_BEFORE_AUTHORITY.with(|hook| {
        hook.replace(Some(Box::new(move || {
            fs::rename(&paths.0, &paths.1).unwrap();
            fs::rename(&paths.2, &paths.0).unwrap();
        })));
    });
    let reopened = PackedCatalog::open(&root, crate::Durability::Durable);
    assert_eq!(publication_names(&displaced), old_names);
    assert_eq!(publication_names(&root), other_names);
    if let Ok(mut opened) = reopened {
        assert_value(&mut opened, original);
    }
    let mut locked_original = PackedCatalog::open(&displaced, crate::Durability::Durable).unwrap();
    assert_value(&mut locked_original, original);
}
