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

/// SQLite steps spent finding the next commit, at most, over a whole linear history
/// of `commits` discovered tip first and then staged root first, as staging does.
fn most_scheduling_steps_per_call(commits: u32) -> (u64, u64) {
    let directory = tempfile::tempdir().unwrap();
    // Deferred durability: what is counted is SQLite's steps, not its syncs.
    let mut journal =
        ImportJournal::open_deferred(directory.path().join("import.sqlite"), b"snapshot").unwrap();
    let oid = |n: u32| n.to_be_bytes().to_vec();
    let parents = |n: u32| if n == 0 { vec![] } else { vec![oid(n - 1)] };
    let mut most_discovery = 0;
    let discovery = journal.begin_discovery().unwrap();
    let tip = commits - 1;
    discovery.add_pending(&oid(tip), &parents(tip)).unwrap();
    let mut before = journal_steps(&discovery);
    loop {
        let missing = discovery.missing_parents(1).unwrap();
        let after = journal_steps(&discovery);
        most_discovery = most_discovery.max(after - before);
        let Some(next) = missing.into_iter().next() else {
            break;
        };
        let n = u32::from_be_bytes(next.try_into().unwrap());
        discovery.add_pending(&oid(n), &parents(n)).unwrap();
        before = journal_steps(&discovery);
    }
    discovery.commit().unwrap();

    let mut most_ready = 0;
    loop {
        let before = journal.scheduling_steps();
        let ready = journal.ready(1).unwrap();
        most_ready = most_ready.max(journal.scheduling_steps() - before);
        let Some(work) = ready.into_iter().next() else {
            break;
        };
        let n = u32::from_be_bytes(work.oid.clone().try_into().unwrap());
        journal.complete(&work.oid, native(n as u8)).unwrap();
    }
    assert_eq!(journal.progress().unwrap(), (commits as usize, 0));
    (most_discovery, most_ready)
}

fn journal_steps(discovery: &wheat_git::journal::JournalDiscovery<'_>) -> u64 {
    discovery.scheduling_steps()
}

/// Finding the next commit to discover or stage reads an index, not every pending
/// commit: a history ten times longer costs no more per call.
#[test]
fn finding_the_next_commit_does_not_grow_with_the_history() {
    let short = most_scheduling_steps_per_call(200);
    let long = most_scheduling_steps_per_call(2_000);
    assert_eq!(short, long, "steps per call grew with the history");
    // A bound in steps, so a scan slipping back in fails here at any size.
    assert!(long.0 <= 64 && long.1 <= 64, "{long:?}");
}
