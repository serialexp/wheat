use super::*;

#[test]
fn returned_error_after_head_rename_preserves_recovery_evidence() {
    use crate::publication_fault::capture;

    fn run(fail_at: Option<usize>) -> Vec<&'static str> {
        let root = tempfile::tempdir().unwrap();
        let mut catalog =
            PackedCatalog::open_with_test_threshold(root.path(), crate::Durability::Durable, 1)
                .unwrap();
        let value = record(b"before failed head barrier");
        catalog.put_records(&[value]).unwrap();
        catalog
            .put_records(&[record(b"second pack for non-noop repack")])
            .unwrap();
        let original = publication_names(root.path());
        let (result, sites) = capture(fail_at, || {
            let result = repack(&mut catalog);
            drop(catalog);
            result
        });
        if fail_at.is_some() {
            assert!(result.is_err());
            let staged = publication_names(root.path());
            assert!(original.0.iter().all(|name| staged.0.contains(name)));
            assert!(original.1.iter().all(|name| staged.1.contains(name)));
            let session = root.path().join(SESSION_FILE);
            assert!(
                session.exists(),
                "the returned error dropped the unclean marker"
            );
            // The marker is not durable evidence. Even if it is absent after a
            // power interruption, a failed recovery barrier must leave both
            // generations intact, then another retry can safely retire the old one.
            fs::remove_file(session).unwrap();
            let before_retry = publication_names(root.path());
            let (_, retry_sites) = capture(Some(0), || {
                assert!(PackedCatalog::open(root.path(), crate::Durability::Durable).is_err());
            });
            assert_eq!(retry_sites[0], "catalog.recovery-head-sync");
            assert_eq!(publication_names(root.path()), before_retry);
            let mut recovered =
                PackedCatalog::open(root.path(), crate::Durability::Durable).unwrap();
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

#[test]
fn catalog_returned_error_matrix() {
    use crate::publication_fault::capture;
    #[derive(Clone, Copy, Debug)]
    enum Scenario {
        Init,
        Seal,
        Repack,
        Rollback,
        RecoverNew,
    }

    for scenario in [
        Scenario::Init,
        Scenario::Seal,
        Scenario::Repack,
        Scenario::Rollback,
        Scenario::RecoverNew,
    ] {
        let run = |failure: Option<usize>| {
            let root = tempfile::tempdir().unwrap();
            let retained = record(b"retained through every catalog failure");
            let other = record(b"second segment to force a repack");
            let mut writer = None;
            if !matches!(scenario, Scenario::Init) {
                let mut catalog = PackedCatalog::open_with_test_threshold(
                    root.path(),
                    crate::Durability::Durable,
                    1,
                )
                .unwrap();
                catalog.put_records(&[retained]).unwrap();
                if !matches!(scenario, Scenario::Seal) {
                    catalog.put_records(&[other]).unwrap();
                }
                writer = Some(catalog);
            }
            if matches!(scenario, Scenario::Rollback | Scenario::RecoverNew) {
                let mut catalog = writer.take().unwrap();
                catalog.test_set_repack_failpoint(if matches!(scenario, Scenario::Rollback) {
                    RepackFailpoint::AfterIntent
                } else {
                    RepackFailpoint::AfterHead
                });
                assert!(repack(&mut catalog).is_err());
            }
            if writer.is_some() || !matches!(scenario, Scenario::Init) {
                fs::write(root.path().join("segments").join("foreign"), b"keep").unwrap();
            }
            let (result, sites) = capture(failure, || -> Result<(), CatalogError> {
                match scenario {
                    Scenario::Init | Scenario::Rollback | Scenario::RecoverNew => {
                        drop(PackedCatalog::open(
                            root.path(),
                            crate::Durability::Durable,
                        )?);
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
            let mut reopened = PackedCatalog::open(root.path(), crate::Durability::Durable)
                .unwrap_or_else(|error| panic!("{scenario:?} at {failure:?} ({sites:?}): {error}"));
            if !matches!(scenario, Scenario::Init) {
                assert_value(&mut reopened, retained);
                assert_eq!(
                    fs::read(root.path().join("segments").join("foreign")).unwrap(),
                    b"keep"
                );
            }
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
        let mut catalog =
            PackedCatalog::open_with_test_threshold(path, crate::Durability::Durable, 1).unwrap();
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
