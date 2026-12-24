use wheat_core::{ApplicationId, ChangeId, RevisionId, ViewId};
use wheat_git::journal::{ImportJournal, JournalError, LfsDecision, LfsPolicy, NativeResult};

fn native(seed: u8) -> NativeResult {
    NativeResult {
        change_id: ChangeId::from_bytes([seed; 16]),
        revision_id: RevisionId::from_digest([seed; 32]),
        view_id: ViewId::from_digest([seed.wrapping_add(1); 32]),
        application_id: ApplicationId::from_digest([seed.wrapping_add(2); 32]),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn journal_open_returned_error_sweep() {
    use std::{fs, path::Path};
    use wheat_store::publication_fault::capture;

    let setup = || {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().canonicalize().unwrap().join("imports");
        fs::create_dir(&parent).unwrap();
        fs::write(parent.join("previous.sqlite"), b"other import").unwrap();
        let path = parent.join("new/import.sqlite");
        (root, path)
    };
    for mode in ["durable", "rollover"] {
        let open = |path: &Path| match mode {
            "durable" => ImportJournal::open(path, b"snapshot"),
            "rollover" => {
                ImportJournal::open_for_rollover(path, b"snapshot").map(|(journal, bound)| {
                    assert_eq!(bound, b"snapshot");
                    journal
                })
            }
            _ => unreachable!(),
        };
        let (_baseline, path) = setup();
        let (result, sites) = capture(None, || open(&path).map(drop));
        result.unwrap();
        let ancestor_syncs = path.parent().unwrap().ancestors().count();
        let terminal = match mode {
            "durable" => 2,
            "rollover" => 4,
            _ => unreachable!(),
        };
        assert_eq!(
            sites.len(),
            ancestor_syncs + 4 + terminal,
            "{mode}: {sites:?}"
        );
        assert_eq!(
            sites
                .iter()
                .filter(|site| **site == "durability.device-flush")
                .count(),
            terminal / 2
        );
        assert!(
            sites[..ancestor_syncs]
                .iter()
                .all(|site| site.starts_with("durability.")),
            "{mode}: {sites:?}"
        );
        assert_eq!(
            &sites[ancestor_syncs..ancestor_syncs + 3],
            &[
                "git.journal.sqlite-open",
                "git.journal.sqlite-enable-wal",
                "git.journal.sqlite-schema"
            ]
        );
        for (ordinal, site) in sites.iter().enumerate() {
            let (root, path) = setup();
            let (result, reached) = capture(Some(ordinal), || open(&path).map(drop));
            let label = format!("{mode} {ordinal}: {site}, trace {reached:?}");
            assert_eq!(reached.get(ordinal), Some(site), "{label}");
            assert!(
                matches!(result, Err(JournalError::Io(_))),
                "{label}: {result:?}"
            );
            let lock = path.with_added_extension("lock");
            if lock.exists() {
                // A leftover ownership entry is not ours to truncate or delete on
                // retry. Opening it must leave its bytes alone and release the lock.
                fs::write(&lock, b"existing lock contents").unwrap();
            }
            let had_lock = lock.exists();
            let mut journal = open(&path).unwrap();
            if had_lock {
                assert_eq!(
                    fs::read(&lock).unwrap(),
                    b"existing lock contents",
                    "{label}"
                );
            }
            journal.add_pending(b"root", &[]).unwrap();
            journal.complete(b"root", native(1)).unwrap();
            drop(journal);
            assert!(matches!(
                ImportJournal::open(&path, b"other snapshot"),
                Err(JournalError::SnapshotMismatch)
            ));
            assert_eq!(
                open(&path).unwrap().result(b"root").unwrap(),
                Some(native(1)),
                "{label}"
            );
            assert_eq!(
                fs::read(root.path().join("imports/previous.sqlite")).unwrap(),
                b"other import",
                "{label}"
            );
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn durable_journal_retry_does_not_skip_ancestor_sync() {
    use wheat_store::publication_fault::capture;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("new/import.sqlite");
    let (first, first_trace) = capture(Some(0), || {
        ImportJournal::open(&path, b"snapshot").map(drop)
    });
    assert!(matches!(first, Err(JournalError::Io(_))));
    assert!(path.parent().unwrap().is_dir());
    assert!(!path.exists());
    assert_eq!(first_trace.len(), 1, "{first_trace:?}");
    assert!(first_trace[0].starts_with("durability."), "{first_trace:?}");

    // The first failure left the directory visible, not durable. A second error
    // before SQLite's pathname handoff must still stop the retry at the barrier.
    let (second, second_trace) = capture(Some(0), || {
        ImportJournal::open(&path, b"snapshot").map(drop)
    });
    assert!(matches!(second, Err(JournalError::Io(_))));
    assert_eq!(second_trace, first_trace);
    assert!(!path.exists());
    assert!(!path.with_added_extension("lock").exists());
    ImportJournal::open(&path, b"snapshot").unwrap();
}

#[cfg(not(target_os = "macos"))]
#[test]
fn journal_checkpoint_returned_error_sweep() {
    use wheat_store::publication_fault::capture;

    let mappings = [
        (b"child".to_vec(), native(2)),
        (b"grandchild".to_vec(), native(3)),
    ];
    let setup = || {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("import.sqlite");
        let mut journal = ImportJournal::open(&path, b"snapshot").unwrap();
        journal.add_pending(b"root", &[]).unwrap();
        journal.add_pending(b"child", &[b"root".to_vec()]).unwrap();
        journal
            .add_pending(b"grandchild", &[b"child".to_vec()])
            .unwrap();
        journal.complete(b"root", native(1)).unwrap();
        drop(journal);
        (root, path)
    };
    // Own the journal inside the operation so the returned error drops it as the
    // staged importer does. No test-only rollback or repair is performed.
    let checkpoint = |mut journal: ImportJournal| -> Result<(), JournalError> {
        journal.begin_preparing()?;
        for (oid, result) in &mappings {
            journal.prepare(oid, *result)?;
        }
        journal.commit_preparing()?;
        journal.complete_many(&mappings)
    };
    let (_baseline, path) = setup();
    let journal = ImportJournal::open(&path, b"snapshot").unwrap();
    let (result, sites) = capture(None, || checkpoint(journal));
    result.unwrap();
    let parent_sync = "durability.directory-sync";
    assert_eq!(
        sites,
        [
            "git.journal.sqlite-commit-preparing",
            parent_sync,
            "durability.device-flush",
            "git.journal.sqlite-commit-promotion",
            parent_sync,
            "durability.device-flush",
        ]
    );
    for (ordinal, site) in sites.iter().enumerate() {
        let (_root, path) = setup();
        let journal = ImportJournal::open(&path, b"snapshot").unwrap();
        let (result, reached) = capture(Some(ordinal), || checkpoint(journal));
        let label = format!("{ordinal}: {site}, trace {reached:?}");
        assert_eq!(reached.get(ordinal), Some(site), "{label}");
        assert!(
            matches!(result, Err(JournalError::Io(_))),
            "{label}: {result:?}"
        );
        let mut retry = ImportJournal::open(&path, b"snapshot").unwrap();
        assert_eq!(retry.result(b"root").unwrap(), Some(native(1)), "{label}");
        for (oid, result) in &mappings {
            assert_eq!(
                retry.result(oid).unwrap(),
                (ordinal >= 4).then_some(*result),
                "{label}"
            );
            assert_eq!(
                retry.mapping(oid).unwrap(),
                (ordinal != 0).then_some(*result),
                "{label}"
            );
        }
        if ordinal >= 3 {
            retry.complete_many(&mappings).unwrap();
            drop(retry);
        } else {
            checkpoint(retry).unwrap();
        }
        let retry = ImportJournal::open(&path, b"snapshot").unwrap();
        for (oid, result) in &mappings {
            assert_eq!(retry.result(oid).unwrap(), Some(*result), "{label}");
        }
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn durable_journal_refuses_to_acknowledge_promotion_and_visible_rollover_without_a_barrier() {
    use wheat_store::publication_fault::capture;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("resume.sqlite");
    let mut journal = ImportJournal::open(&path, b"old").unwrap();
    journal.add_pending(b"root", &[]).unwrap();
    journal.complete(b"root", native(1)).unwrap();
    let (result, sites) = capture(None, || journal.complete(b"root", native(1)));
    result.unwrap();
    assert_eq!(sites.last(), Some(&"durability.device-flush"));
    let ordinal = sites.len() - 1;
    let (failed, replay) = capture(Some(ordinal), || journal.complete(b"root", native(1)));
    assert!(failed.is_err());
    assert_eq!(sites, replay);
    let rollover = || {
        let (mut journal, _) = ImportJournal::open_for_rollover(&path, b"new")?;
        let rollover = journal.begin_rollover()?;
        rollover.mark_reachable()?;
        rollover.finish(b"new")
    };
    drop(journal);
    let (result, sites) = capture(None, rollover);
    assert_eq!(result.unwrap().pruned, 1);
    assert_eq!(sites.last(), Some(&"durability.device-flush"));
    let open = || ImportJournal::open_for_rollover(&path, b"new");
    let (matched, sites) = capture(None, open);
    assert_eq!(matched.unwrap().1, b"new");
    let ordinal = sites
        .iter()
        .rposition(|site| *site == "durability.device-flush")
        .unwrap();
    let (failed, replay) = capture(Some(ordinal), open);
    assert!(failed.is_err());
    assert_eq!(sites, replay);
}

#[test]
fn restart_preserves_pending_and_completed_work() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("import.sqlite");
    {
        let mut journal = ImportJournal::open(&path, b"snapshot").unwrap();
        journal.add_pending(b"root", &[]).unwrap();
        journal.add_pending(b"child", &[b"root".to_vec()]).unwrap();
        journal.complete(b"root", native(1)).unwrap();
    }
    let journal = ImportJournal::open(&path, b"snapshot").unwrap();
    assert_eq!(journal.result(b"root").unwrap(), Some(native(1)));
    assert_eq!(journal.result(b"child").unwrap(), None);
    assert_eq!(journal.ready(1).unwrap()[0].oid, b"child");
}

#[test]
fn journals_of_another_format_version_are_rejected() {
    for version in [1, 2, 3, 4, 6] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("import.sqlite");
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE journal_identity (singleton INTEGER PRIMARY KEY, format_version INTEGER NOT NULL, source_snapshot BLOB NOT NULL);\
                 INSERT INTO journal_identity VALUES (1, {version}, X'736E617073686F74');"
            ))
            .unwrap();
        drop(connection);

        assert!(matches!(
            ImportJournal::open(&path, b"snapshot"),
            Err(JournalError::SnapshotMismatch)
        ));
    }
}

#[test]
fn lfs_policy_and_decisions_persist_across_reopening() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("import.sqlite");
    let expanded = wheat_core::VerifiedContent::new(b"object".to_vec()).id();
    let policy = LfsPolicy::Expand {
        allow_missing: true,
    };
    {
        let journal = ImportJournal::open(&path, b"snapshot").unwrap();
        journal.bind_lfs_policy(policy).unwrap();
        journal.bind_lfs_policy(policy).unwrap();
        journal
            .record_lfs_object(&[1; 32], 6, LfsDecision::Expanded(expanded))
            .unwrap();
        journal
            .record_lfs_object(&[2; 32], 9, LfsDecision::Missing)
            .unwrap();
    }
    let journal = ImportJournal::open(&path, b"snapshot").unwrap();
    assert!(matches!(
        journal.bind_lfs_policy(LfsPolicy::Literal),
        Err(JournalError::LfsPolicyMismatch {
            journal: LfsPolicy::Expand {
                allow_missing: true
            },
            requested: LfsPolicy::Literal,
        })
    ));
    journal.bind_lfs_policy(policy).unwrap();
    assert_eq!(
        journal.lfs_object(&[1; 32], 6).unwrap(),
        Some(LfsDecision::Expanded(expanded))
    );
    assert_eq!(
        journal.lfs_object(&[2; 32], 9).unwrap(),
        Some(LfsDecision::Missing)
    );
    // An object is its digest and its size together.
    assert_eq!(journal.lfs_object(&[1; 32], 7).unwrap(), None);
    assert_eq!(journal.lfs_object(&[3; 32], 6).unwrap(), None);
}

#[test]
fn source_snapshot_mismatch_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("import.sqlite");
    drop(ImportJournal::open(&path, b"first").unwrap());
    assert!(matches!(
        ImportJournal::open(&path, b"second"),
        Err(JournalError::SnapshotMismatch)
    ));
}

#[test]
fn ready_requires_every_parent_and_preserves_parent_order() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("import.sqlite");
    let mut journal = ImportJournal::open(path, b"snapshot").unwrap();
    journal.add_pending(b"first", &[]).unwrap();
    journal.add_pending(b"second", &[]).unwrap();
    journal
        .add_pending(b"merge", &[b"first".to_vec(), b"second".to_vec()])
        .unwrap();
    journal.complete(b"first", native(1)).unwrap();
    assert_eq!(journal.ready(10).unwrap()[0].oid, b"second");
    journal.complete(b"second", native(2)).unwrap();
    let ready = journal.ready(10).unwrap();
    assert_eq!(ready[0].oid, b"merge");
    assert_eq!(ready[0].parents, [b"first".to_vec(), b"second".to_vec()]);
}

#[test]
fn duplicate_completion_is_idempotent_but_conflict_fails() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal =
        ImportJournal::open(directory.path().join("import.sqlite"), b"snapshot").unwrap();
    journal.add_pending(b"oid", &[]).unwrap();
    journal.complete(b"oid", native(1)).unwrap();
    journal.complete(b"oid", native(1)).unwrap();
    assert!(matches!(
        journal.complete(b"oid", native(2)),
        Err(JournalError::ConflictingCompletion)
    ));
}

#[test]
fn completion_cannot_skip_missing_or_incomplete_parent() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal =
        ImportJournal::open(directory.path().join("import.sqlite"), b"snapshot").unwrap();
    journal
        .add_pending(b"child", &[b"parent".to_vec()])
        .unwrap();
    assert!(matches!(
        journal.complete(b"child", native(2)),
        Err(JournalError::IncompleteParents)
    ));
    journal.add_pending(b"parent", &[]).unwrap();
    assert!(matches!(
        journal.complete(b"child", native(2)),
        Err(JournalError::IncompleteParents)
    ));
    assert_eq!(journal.result(b"child").unwrap(), None);
    journal.complete(b"parent", native(1)).unwrap();
    journal.complete(b"child", native(2)).unwrap();
}

#[test]
fn prepared_parents_schedule_dependents_without_becoming_completed() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal =
        ImportJournal::open(directory.path().join("import.sqlite"), b"snapshot").unwrap();
    journal.add_pending(b"root", &[]).unwrap();
    journal.add_pending(b"child", &[b"root".to_vec()]).unwrap();

    journal.begin_preparing().unwrap();
    journal.prepare(b"root", native(1)).unwrap();
    assert_eq!(journal.result(b"root").unwrap(), None);
    assert_eq!(journal.mapping(b"root").unwrap(), Some(native(1)));
    assert_eq!(journal.ready(1).unwrap()[0].oid, b"child");
    journal.prepare(b"child", native(2)).unwrap();
    journal.commit_preparing().unwrap();

    let prepared = journal.prepared(2).unwrap();
    assert_eq!(
        prepared
            .iter()
            .map(|(oid, _)| oid.as_slice())
            .collect::<Vec<_>>(),
        vec![b"root".as_slice(), b"child".as_slice()]
    );
    journal.complete_many(&prepared).unwrap();
    assert_eq!(journal.result(b"root").unwrap(), Some(native(1)));
    assert_eq!(journal.result(b"child").unwrap(), Some(native(2)));
}

#[test]
fn complete_many_accepts_a_child_before_its_parent_in_the_same_set() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal =
        ImportJournal::open(directory.path().join("import.sqlite"), b"snapshot").unwrap();
    journal.add_pending(b"root", &[]).unwrap();
    journal.add_pending(b"child", &[b"root".to_vec()]).unwrap();
    journal.begin_preparing().unwrap();
    journal.prepare(b"root", native(1)).unwrap();
    journal.prepare(b"child", native(2)).unwrap();
    journal.commit_preparing().unwrap();

    journal
        .complete_many(&[
            (b"child".to_vec(), native(2)),
            (b"root".to_vec(), native(1)),
        ])
        .unwrap();
    assert_eq!(journal.result(b"root").unwrap(), Some(native(1)));
    assert_eq!(journal.result(b"child").unwrap(), Some(native(2)));
}

#[test]
fn complete_many_rejects_a_subset_without_its_prepared_parent_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal =
        ImportJournal::open(directory.path().join("import.sqlite"), b"snapshot").unwrap();
    journal.add_pending(b"root", &[]).unwrap();
    journal.add_pending(b"child", &[b"root".to_vec()]).unwrap();
    journal.begin_preparing().unwrap();
    journal.prepare(b"root", native(1)).unwrap();
    journal.prepare(b"child", native(2)).unwrap();
    journal.commit_preparing().unwrap();

    assert!(matches!(
        journal.complete_many(&[(b"child".to_vec(), native(2))]),
        Err(JournalError::IncompleteParents)
    ));
    assert_eq!(journal.result(b"root").unwrap(), None);
    assert_eq!(journal.result(b"child").unwrap(), None);
    assert_eq!(journal.prepared(2).unwrap().len(), 2);
}

#[test]
fn complete_many_rejects_a_missing_parent_even_if_the_child_is_prepared() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("import.sqlite");
    let mut journal = ImportJournal::open(&path, b"snapshot").unwrap();
    journal
        .add_pending(b"child", &[b"missing".to_vec()])
        .unwrap();
    drop(journal);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "INSERT INTO prepared_work(oid, change_id, revision_id, view_id, application_id) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![b"child", native(2).change_id.as_bytes().as_slice(), native(2).revision_id.as_bytes().as_slice(), native(2).view_id.as_bytes().as_slice(), native(2).application_id.as_bytes().as_slice()],
        )
        .unwrap();
    drop(connection);
    let mut journal = ImportJournal::open(&path, b"snapshot").unwrap();

    assert!(matches!(
        journal.complete_many(&[(b"child".to_vec(), native(2))]),
        Err(JournalError::IncompleteParents)
    ));
    assert_eq!(journal.result(b"child").unwrap(), None);
}

#[test]
fn complete_many_is_atomic_when_any_prepared_mapping_conflicts() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal =
        ImportJournal::open(directory.path().join("import.sqlite"), b"snapshot").unwrap();
    journal.add_pending(b"first", &[]).unwrap();
    journal.add_pending(b"second", &[]).unwrap();
    journal.begin_preparing().unwrap();
    journal.prepare(b"first", native(1)).unwrap();
    journal.prepare(b"second", native(2)).unwrap();
    journal.commit_preparing().unwrap();

    assert!(matches!(
        journal.complete_many(&[
            (b"first".to_vec(), native(1)),
            (b"second".to_vec(), native(3)),
        ]),
        Err(JournalError::ConflictingCompletion)
    ));
    assert_eq!(journal.result(b"first").unwrap(), None);
    assert_eq!(journal.result(b"second").unwrap(), None);
    assert_eq!(journal.prepared(2).unwrap().len(), 2);
}

#[test]
fn exclusive_ownership_is_released_on_drop() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("import.sqlite");
    let first = ImportJournal::open(&path, b"snapshot").unwrap();
    assert!(matches!(
        ImportJournal::open(&path, b"snapshot"),
        Err(JournalError::AlreadyOwned(_))
    ));
    drop(first);
    assert!(ImportJournal::open(&path, b"snapshot").is_ok());
}

#[test]
fn completed_mapping_pages_are_bounded_and_exhaustive() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal =
        ImportJournal::open(directory.path().join("import.sqlite"), b"snapshot").unwrap();
    for n in (0..7u8).rev() {
        journal.add_pending(&[n], &[]).unwrap();
        journal.complete(&[n], native(n)).unwrap();
    }
    let mut after = None::<Vec<u8>>;
    let mut seen = Vec::new();
    loop {
        let page = journal.completed(after.as_deref(), 2).unwrap();
        assert!(page.len() < 3);
        if page.is_empty() {
            break;
        }
        for (oid, _) in page {
            seen.push(oid[0]);
            after = Some(oid);
        }
    }
    assert_eq!(seen, (0..7).collect::<Vec<_>>());
}

/// Fails unless the journal's trigger-kept scheduling state equals a recount from its
/// work, parents and prepared mappings.
fn assert_scheduling_state_exact(path: &std::path::Path) {
    let connection = rusqlite::Connection::open(path).unwrap();
    let wrong: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM work w WHERE w.unmet_parents != (
                 SELECT COUNT(*) FROM work_parent p
                 LEFT JOIN work parent ON parent.oid = p.parent_oid
                 WHERE p.oid = w.oid AND (parent.oid IS NULL OR (parent.status != 1
                     AND p.parent_oid NOT IN (SELECT oid FROM prepared_work))))",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(wrong, 0, "unmet_parents disagrees with a recount");
    let column = |sql: &str| {
        let mut statement = connection.prepare(sql).unwrap();
        statement
            .query_map([], |row| row.get::<_, Vec<u8>>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        column("SELECT oid FROM missing_parent ORDER BY oid"),
        column(
            "SELECT DISTINCT p.parent_oid FROM work_parent p \
             WHERE p.parent_oid NOT IN (SELECT oid FROM work) ORDER BY 1"
        ),
        "missing_parent disagrees with a recount"
    );
}

#[test]
fn scheduling_state_follows_every_kind_of_change() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("import.sqlite");
    let mut journal = ImportJournal::open(&path, b"snapshot").unwrap();
    let check = |journal: ImportJournal| {
        drop(journal);
        assert_scheduling_state_exact(&path);
        ImportJournal::open_for_rollover(&path, b"snapshot")
            .unwrap()
            .0
    };

    // Discovered tip first, as staging does: a merge of two lines, one naming the same
    // parent twice, and a parent that is never discovered.
    let discovery = journal.begin_discovery().unwrap();
    discovery
        .add_pending(b"merge", &[b"left".to_vec(), b"right".to_vec()])
        .unwrap();
    discovery
        .add_pending(b"right", &[b"root".to_vec(), b"root".to_vec()])
        .unwrap();
    assert_eq!(
        discovery.missing_parents(10).unwrap(),
        [b"left".to_vec(), b"root".to_vec()]
    );
    discovery.add_pending(b"left", &[b"root".to_vec()]).unwrap();
    discovery.add_pending(b"root", &[]).unwrap();
    discovery
        .add_pending(b"orphan", &[b"gone".to_vec()])
        .unwrap();
    assert_eq!(discovery.missing_parents(10).unwrap(), [b"gone".to_vec()]);
    discovery.commit().unwrap();
    journal = check(journal);
    assert_eq!(journal.ready(10).unwrap()[0].oid, b"root");

    // An uncommitted discovery leaves nothing behind.
    let discovery = journal.begin_discovery().unwrap();
    discovery.add_pending(b"gone", &[]).unwrap();
    drop(discovery);
    assert_eq!(journal.missing_parents(10).unwrap(), [b"gone".to_vec()]);
    journal = check(journal);

    // Preparing makes children ready; a reset of prepared work takes that back.
    journal.begin_preparing().unwrap();
    journal.prepare(b"root", native(1)).unwrap();
    journal.commit_preparing().unwrap();
    journal = check(journal);
    let ready = journal.ready(10).unwrap();
    assert_eq!(
        ready
            .iter()
            .map(|work| work.oid.as_slice())
            .collect::<Vec<_>>(),
        [b"right".as_slice(), b"left".as_slice()]
    );
    journal.reset_prepared().unwrap();
    journal = check(journal);
    assert_eq!(journal.ready(10).unwrap()[0].oid, b"root");

    // Prepared then promoted, and completed directly.
    journal.begin_preparing().unwrap();
    journal.prepare(b"root", native(1)).unwrap();
    journal.prepare(b"right", native(2)).unwrap();
    journal.commit_preparing().unwrap();
    let prepared = journal.prepared(10).unwrap();
    journal.complete_many(&prepared).unwrap();
    journal = check(journal);
    journal.complete(b"left", native(3)).unwrap();
    journal = check(journal);
    assert_eq!(journal.ready(10).unwrap()[0].oid, b"merge");

    // Seeding completes work too.
    let seeding = journal.begin_seeding().unwrap();
    seeding
        .complete(b"merge", native(4), native(3).view_id)
        .unwrap();
    seeding.commit().unwrap();
    journal = check(journal);

    // A rollover to a tip that reaches only `left` prunes the rest, the orphan and its
    // missing parent included.
    let rollover = journal.begin_rollover().unwrap();
    rollover.add_tip(b"left", &[b"root".to_vec()]).unwrap();
    rollover.mark_reachable().unwrap();
    rollover.finish(b"snapshot").unwrap();
    journal = check(journal);
    assert!(journal.missing_parents(10).unwrap().is_empty());
    assert_eq!(journal.progress().unwrap(), (2, 0));
}

#[cfg(target_os = "macos")]
mod strict_darwin {
    use super::*;
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use wheat_core::ContentId;
    use wheat_store::publication_fault::capture;

    const WAL_BASE_SYNC: &str = "sqlite.strict.wal.base-sync";
    const WAL_DIR_SYNC: &str = "sqlite.strict.wal.directory-sync";
    const WAL_DEVICE_SYNC: &str = "sqlite.strict.wal.device-sync";
    const DB_DEVICE_SYNC: &str = "sqlite.strict.database.device-sync";

    fn occurrence(sites: &[&str], site: &str) -> usize {
        sites
            .iter()
            .position(|&actual| actual == site)
            .unwrap_or_else(|| panic!("missing {site}: {sites:?}"))
    }

    fn sqlite_failure<T>(result: Result<T, JournalError>, code: i32) {
        match result {
            Err(JournalError::Sqlite(rusqlite::Error::SqliteFailure(error, _))) => {
                assert_eq!(error.extended_code.get(), code);
            }
            Err(error) => panic!("expected SQLite sync failure {code}, got {error:?}"),
            Ok(_) => panic!("expected SQLite sync failure {code}, got success"),
        }
    }

    fn fsync_failure<T>(result: Result<T, JournalError>) {
        sqlite_failure(result, rusqlite::ffi::SQLITE_IOERR_FSYNC);
    }

    fn pending() -> (tempfile::TempDir, PathBuf, ImportJournal) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("resume.sqlite");
        let mut journal = ImportJournal::open(&path, b"old").unwrap();
        journal.add_pending(b"kept", &[]).unwrap();
        journal.complete(b"kept", native(1)).unwrap();
        journal.add_pending(b"child", &[b"kept".to_vec()]).unwrap();
        journal.begin_preparing().unwrap();
        journal.prepare(b"child", native(2)).unwrap();
        journal.commit_preparing().unwrap();
        (temp, path, journal)
    }

    fn wal(path: &Path) -> PathBuf {
        path.with_extension("sqlite-wal")
    }

    fn assert_orphan_refused(suffix: &str) {
        use std::os::unix::fs::MetadataExt;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("resume.sqlite");
        let sidecar = root.path().join(format!("resume.sqlite{suffix}"));
        let contents = b"unclaimed journal evidence\0\xff";
        fs::write(&sidecar, contents).unwrap();
        let identity = |metadata: fs::Metadata| (metadata.dev(), metadata.ino());
        let before = identity(fs::symlink_metadata(&sidecar).unwrap());
        // An ownership lock from a previous attempt is not database provenance.
        let lock = path.with_added_extension("lock");
        fs::write(&lock, b"existing lock contents").unwrap();
        let lock_before = identity(fs::symlink_metadata(&lock).unwrap());
        for rollover in [false, true] {
            let (result, sites) = capture(None, || {
                if rollover {
                    ImportJournal::open_for_rollover(&path, b"snapshot").map(drop)
                } else {
                    ImportJournal::open(&path, b"snapshot").map(drop)
                }
            });
            assert!(
                path.symlink_metadata()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
                "{suffix}: SQLite created a main database: {result:?}, {sites:?}"
            );
            assert_eq!(fs::read(&sidecar).unwrap(), contents, "{suffix}");
            assert_eq!(
                identity(fs::symlink_metadata(&sidecar).unwrap()),
                before,
                "{suffix}"
            );
            assert_eq!(fs::read(&lock).unwrap(), b"existing lock contents");
            assert_eq!(identity(fs::symlink_metadata(&lock).unwrap()), lock_before);
            assert!(
                matches!(result, Err(JournalError::Io(ref error)) if error.kind() == std::io::ErrorKind::InvalidData),
                "{suffix}: {result:?}"
            );
            assert!(
                sites
                    .iter()
                    .all(|site| !site.starts_with("git.journal.sqlite-")
                        && !site.starts_with("sqlite.strict.")),
                "{suffix}: refusal must precede opening/configuring SQLite: {sites:?}"
            );
        }
        // Once the operator moves the evidence aside, ordinary creation works
        // again and the failed opens did not retain ownership.
        let preserved = root.path().join("preserved");
        fs::rename(sidecar, &preserved).unwrap();
        let (db, bound) = ImportJournal::open_for_rollover(&path, b"fresh").unwrap();
        assert_eq!(bound, b"fresh");
        db.close().unwrap();
        ImportJournal::open(&path, b"fresh")
            .unwrap()
            .close()
            .unwrap();
        assert_eq!(fs::read(&preserved).unwrap(), contents);
        assert_eq!(identity(fs::symlink_metadata(preserved).unwrap()), before);
    }

    #[test]
    fn strict_open_refuses_orphan_wal() {
        assert_orphan_refused("-wal");
    }

    #[test]
    fn strict_open_refuses_orphan_rollback_journal() {
        assert_orphan_refused("-journal");
    }

    #[test]
    fn strict_open_refuses_orphan_shm() {
        assert_orphan_refused("-shm");
    }

    #[test]
    fn strict_open_refuses_fresh_wal_and_rollback_journal_boundary_failures() {
        let setup = || {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("imports");
            fs::create_dir(&parent).unwrap();
            fs::write(parent.join("previous.sqlite"), b"other import").unwrap();
            (root, parent.join("new/import.sqlite"))
        };
        let (_baseline, path) = setup();
        let (result, sites) = capture(None, || ImportJournal::open(&path, b"snapshot"));
        result.unwrap().close().unwrap();
        for site in [
            "sqlite.strict.journal.base-sync",
            "sqlite.strict.journal.directory-sync",
            "sqlite.strict.journal.device-sync",
            "sqlite.strict.database.base-sync",
            "sqlite.strict.database.directory-sync",
            DB_DEVICE_SYNC,
            "sqlite.strict.delete.unlink",
            "sqlite.strict.delete.directory-sync",
            "sqlite.strict.delete.device-sync",
            WAL_BASE_SYNC,
            WAL_DIR_SYNC,
            WAL_DEVICE_SYNC,
        ] {
            let cut = occurrence(&sites, site);
            let (root, path) = setup();
            let (result, reached) = capture(Some(cut), || ImportJournal::open(&path, b"snapshot"));
            assert_eq!(reached.get(cut), Some(&site), "{reached:?}");
            assert!(
                matches!(result, Err(JournalError::Sqlite(_))),
                "{site}: {reached:?}"
            );
            let lock = path.with_added_extension("lock");
            fs::write(&lock, b"existing lock contents").unwrap();
            let mut retry = ImportJournal::open(&path, b"snapshot").unwrap();
            retry.add_pending(b"root", &[]).unwrap();
            retry.complete(b"root", native(1)).unwrap();
            retry.close().unwrap();
            assert_eq!(fs::read(lock).unwrap(), b"existing lock contents");
            assert_eq!(
                fs::read(root.path().join("imports/previous.sqlite")).unwrap(),
                b"other import"
            );
            assert!(matches!(
                ImportJournal::open(&path, b"wrong"),
                Err(JournalError::SnapshotMismatch)
            ));
            assert_eq!(
                ImportJournal::open(&path, b"snapshot")
                    .unwrap()
                    .result(b"root")
                    .unwrap(),
                Some(native(1))
            );
        }
    }

    #[test]
    fn strict_preparation_batches_blob_hints_without_autocommits() {
        let (_temp, _, journal) = pending();
        let (result, sites) = capture(None, || -> Result<(), JournalError> {
            journal.begin_preparing()?;
            for n in 0u32..600 {
                journal.record_blob_content(
                    &n.to_le_bytes(),
                    false,
                    ContentId::from_digest([1; 32]),
                )?;
            }
            journal.commit_preparing()
        });
        result.unwrap();
        assert_eq!(
            sites
                .iter()
                .filter(|&&site| site == WAL_DEVICE_SYNC)
                .count(),
            1,
            "{sites:?}"
        );
        assert_eq!(
            journal.blob_content(&599u32.to_le_bytes(), false).unwrap(),
            Some(ContentId::from_digest([1; 32]))
        );
    }

    #[test]
    fn strict_close_surfaces_checkpoint_failure_and_preserves_prepared_ids() {
        let (_baseline, _, journal) = pending();
        let (result, sites) = capture(None, || journal.close());
        result.unwrap();
        for site in [
            WAL_BASE_SYNC,
            "sqlite.strict.database.base-sync",
            DB_DEVICE_SYNC,
        ] {
            let cut = occurrence(&sites, site);
            let (_temp, path, journal) = pending();
            let before = fs::read(wal(&path)).unwrap();
            let (result, reached) = capture(Some(cut), || journal.close());
            assert_eq!(reached.get(cut), Some(&site), "{reached:?}");
            fsync_failure(result);
            assert!(!reached.contains(&"sqlite.strict.delete.unlink"));
            assert_eq!(fs::read(wal(&path)).unwrap(), before);
            let journal = ImportJournal::open(&path, b"old").unwrap();
            assert_eq!(journal.result(b"kept").unwrap(), Some(native(1)));
            assert_eq!(journal.result(b"child").unwrap(), None);
            assert_eq!(journal.mapping(b"child").unwrap(), Some(native(2)));
        }
    }

    #[test]
    fn strict_promotion_refuses_native_wal_sync_failure() {
        let mappings = [(b"child".to_vec(), native(2))];
        let (_baseline, _, mut journal) = pending();
        let (result, sites) = capture(None, || journal.complete_many(&mappings));
        result.unwrap();
        // The staged batch already has a WAL; promotion needs one device flush,
        // not an additional post-COMMIT device flush or a flush per mapping row.
        assert_eq!(
            sites
                .iter()
                .filter(|&&site| site == WAL_DEVICE_SYNC)
                .count(),
            1,
            "{sites:?}"
        );
        assert_eq!(
            sites
                .iter()
                .filter(|&&site| site == "durability.device-flush")
                .count(),
            1,
            "{sites:?}"
        );
        for site in [WAL_BASE_SYNC, WAL_DEVICE_SYNC] {
            let cut = occurrence(&sites, site);
            let (_temp, path, mut journal) = pending();
            let (result, reached) = capture(Some(cut), || journal.complete_many(&mappings));
            assert_eq!(reached.get(cut), Some(&site), "{reached:?}");
            fsync_failure(result);
            fsync_failure(journal.result(b"kept"));
            fsync_failure(journal.complete_many(&mappings));
            drop(journal);
            assert!(fs::metadata(wal(&path)).unwrap().len() > 32);
            let mut retry = ImportJournal::open(&path, b"old").unwrap();
            assert_eq!(retry.result(b"kept").unwrap(), Some(native(1)));
            // Either the original preparation or the now-visible promotion is
            // recovered. Do not regenerate IDs or replace one with absence.
            assert_eq!(retry.mapping(b"child").unwrap(), Some(native(2)));
            retry.complete_many(&mappings).unwrap();
            assert_eq!(retry.result(b"child").unwrap(), Some(native(2)));
        }
    }

    #[test]
    fn strict_reopen_checkpoints_ambiguous_rollover_before_equality() {
        let rollover = |journal: &mut ImportJournal| {
            let rollover = journal.begin_rollover()?;
            rollover.add_tip(b"kept", &[])?;
            rollover.mark_reachable()?;
            rollover.finish(b"new")
        };
        let (_baseline, _, mut journal) = pending();
        let (result, sites) = capture(None, || rollover(&mut journal));
        assert_eq!(result.unwrap().pruned, 1);
        let cut = occurrence(&sites, WAL_BASE_SYNC);
        let fixture = || {
            let (temp, path, mut journal) = pending();
            let (result, reached) = capture(Some(cut), || rollover(&mut journal));
            assert_eq!(reached.get(cut), Some(&WAL_BASE_SYNC), "{reached:?}");
            fsync_failure(result);
            fsync_failure(journal.progress());
            drop(journal);
            assert!(fs::metadata(wal(&path)).unwrap().len() > 32);
            (temp, path)
        };
        let (_adopted, path) = fixture();
        let (result, reopen_sites) =
            capture(None, || ImportJournal::open_for_rollover(&path, b"new"));
        let (journal, bound) = result.unwrap();
        assert!(bound == b"new" || bound == b"old");
        assert_eq!(journal.result(b"kept").unwrap(), Some(native(1)));
        assert_eq!(journal.contains(b"child").unwrap(), bound == b"old");
        assert!(
            occurrence(&reopen_sites, WAL_BASE_SYNC) < occurrence(&reopen_sites, DB_DEVICE_SYNC)
        );
        assert!(
            occurrence(&reopen_sites, DB_DEVICE_SYNC)
                < reopen_sites
                    .iter()
                    .rposition(|&site| site == "durability.device-flush")
                    .unwrap()
        );

        // Reopen can fail inside the checked checkpoint or in the final
        // held-directory/device adoption fence after the checkpoint returns.
        // Neither may claim equality, replace the source ID, or prune again.
        let db_cut = occurrence(&reopen_sites, DB_DEVICE_SYNC);
        let adoption_cut = reopen_sites
            .iter()
            .rposition(|&site| site == "durability.device-flush")
            .unwrap();
        for (cut, site) in [
            (db_cut, DB_DEVICE_SYNC),
            (adoption_cut, "durability.device-flush"),
        ] {
            let (_failed_retry, path) = fixture();
            let before = fs::read(wal(&path)).unwrap();
            let (result, reached) = capture(Some(cut), || {
                ImportJournal::open_for_rollover(&path, b"new")
            });
            assert_eq!(reached.get(cut), Some(&site), "{reached:?}");
            if cut == db_cut {
                fsync_failure(result);
            } else {
                assert!(matches!(result, Err(JournalError::Io(_))));
            }
            assert_eq!(fs::read(wal(&path)).unwrap(), before);
            let (journal, retry_bound) = ImportJournal::open_for_rollover(&path, b"new").unwrap();
            assert_eq!(retry_bound, bound);
            assert_eq!(journal.result(b"kept").unwrap(), Some(native(1)));
            assert_eq!(journal.contains(b"child").unwrap(), bound == b"old");
        }
    }

    fn git_fixture() -> tempfile::TempDir {
        use std::process::Command;
        let source = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "root",
                "--allow-empty",
            ],
        ] {
            let output = Command::new("git")
                .current_dir(source.path())
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        source
    }

    #[tokio::test]
    async fn finalization_holds_journal_lock_through_same_basename_head() {
        use wheat_git::{
            FinalizePhase, StageImportOptions, finalize_import_with_observer, stage_import,
        };
        use wheat_store::{
            ContentStore, LocalPublicationStore, LooseObjectStore, PublicationStore,
        };
        let source = git_fixture();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("import.sqlite");
        let head_path = root.path().join("import.head");
        let objects = LooseObjectStore::new(root.path().join("objects"));
        let content = ContentStore::new(root.path().join("content"));
        let heads = LocalPublicationStore::new(&head_path);
        let options = StageImportOptions::default();
        let stage = stage_import(source.path(), &path, &objects, &content, None, &options)
            .await
            .unwrap();
        assert!(stage.complete);
        let mut reached_publish = false;
        let head = finalize_import_with_observer(
            source.path(),
            &path,
            &objects,
            &content,
            &heads,
            "refs/heads/main",
            &options,
            |phase| {
                if phase == FinalizePhase::HeadInitialize {
                    reached_publish = true;
                    assert!(matches!(
                        ImportJournal::open(&path, b"irrelevant"),
                        Err(JournalError::AlreadyOwned(_))
                    ));
                    assert!(!head_path.exists());
                }
            },
        )
        .await
        .unwrap();
        assert!(reached_publish);
        assert_eq!(heads.read().unwrap(), head);
        assert!(path.with_added_extension("lock").is_file());
        assert!(head_path.with_extension("lock").is_file());
    }

    #[test]
    fn staged_import_refuses_close_failure_before_returning_its_receipt() {
        use wheat_git::{StageImportOptions, StagedImportError, stage_import};
        use wheat_store::{ContentStore, LooseObjectStore};

        let source = git_fixture();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let stage = |root: &Path| {
            runtime.block_on(stage_import(
                source.path(),
                root.join("resume.sqlite"),
                &LooseObjectStore::new(root.join("objects")),
                &ContentStore::new(root.join("content")),
                None,
                &StageImportOptions::default(),
            ))
        };
        let baseline = tempfile::tempdir().unwrap();
        let (result, sites) = capture(None, || stage(baseline.path()));
        let completed = result.unwrap();
        assert!(completed.complete);
        // Fresh setup also syncs the main DB when converting to WAL. The last
        // main sync is the close checkpoint after the promotion committed.
        let cut = sites
            .iter()
            .rposition(|&site| site == DB_DEVICE_SYNC)
            .unwrap();
        assert!(cut > occurrence(&sites, "git.journal.sqlite-commit-promotion"));

        let faulted = tempfile::tempdir().unwrap();
        let (result, reached) = capture(Some(cut), || stage(faulted.path()));
        assert_eq!(reached.get(cut), Some(&DB_DEVICE_SYNC), "{reached:?}");
        let Err(StagedImportError::Journal(error)) = result else {
            panic!("stage must not return a receipt after the shutdown failure: {result:?}");
        };
        fsync_failure::<()>(Err(error));
        let retry = stage(faulted.path()).unwrap();
        assert!(retry.complete);
        assert_eq!(retry.completed_commits, completed.completed_commits);
        let native_by_oid = |staged: wheat_git::StagedImportResult| {
            staged
                .branches
                .into_values()
                .map(|branch| (branch.source_oid, branch.native))
                .collect::<Vec<_>>()
        };
        assert_eq!(native_by_oid(retry), native_by_oid(completed));
    }
}
