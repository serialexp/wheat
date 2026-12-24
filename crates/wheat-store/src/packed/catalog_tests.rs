use std::fs;

use rusqlite::{Connection, params};

use super::active::ActiveError;
use super::catalog::*;
use super::segment::{
    CONTENT_NAMESPACE, CheckedRecord, SegmentError, SegmentRecord, VerifiedPayload,
    test_content_map_kind, test_content_map_root,
};

const LOCATOR_FILE: &str = "catalog-locator.sqlite3";

fn record(bytes: &[u8]) -> CheckedRecord<'_> {
    CheckedRecord::content(wheat_core::VerifiedContent::new(bytes))
}

fn assert_value(store: &mut PackedCatalog, value: CheckedRecord<'_>) {
    let payload = store.get(CONTENT_NAMESPACE, value.digest).unwrap().unwrap();
    assert_eq!((payload.kind(), payload.bytes()), (value.kind, value.bytes));
}

/// A read payload as the kind and bytes a test compares.
fn kind_and_bytes(payload: VerifiedPayload) -> (u16, Vec<u8>) {
    (payload.kind(), payload.into_bytes())
}

fn repack_options() -> CatalogRepackOptions {
    CatalogRepackOptions {
        max_records: 100,
        target_segment_bytes: 32,
    }
}

static NO_BASES: std::collections::BTreeMap<[u8; 32], [u8; 32]> = std::collections::BTreeMap::new();

fn refuse_loose(_: [u8; 32]) -> Result<Vec<u8>, CatalogError> {
    Err(CatalogError::Corrupt("test offers no loose metadata"))
}

/// Metadata input with no delta bases and no loose objects.
fn no_metadata(
    read_loose: &mut dyn FnMut([u8; 32]) -> Result<Vec<u8>, CatalogError>,
) -> MetadataRepackInput<'_> {
    MetadataRepackInput {
        bases: &NO_BASES,
        loose: &[],
        read_loose,
    }
}

fn repack(store: &mut PackedCatalog) -> Result<CatalogRepackReport, CatalogError> {
    let authority = store.physical_authority()?;
    store.repack_structural(
        repack_options(),
        no_content_generation(),
        None,
        authority,
        no_metadata(&mut refuse_loose),
    )
}

#[test]
fn repack_merges_segments_preserves_records_and_second_run_is_noop() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let values = [
        record(b"one authenticated value"),
        record(b"another authenticated value"),
    ];
    let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
    for value in values {
        store.put_records(&[value]).unwrap();
    }
    assert_eq!(publication_names(&root).0.len(), 2);
    let options = CatalogRepackOptions {
        max_records: 100,
        target_segment_bytes: 1 << 20,
    };
    let authority = store.physical_authority().unwrap();
    let report = store
        .repack_structural(
            options,
            no_content_generation(),
            None,
            authority,
            no_metadata(&mut refuse_loose),
        )
        .unwrap();
    assert!(!report.no_op);
    assert_eq!(report.segments_before, 2);
    assert_eq!(report.segments_after, 1);
    assert_eq!(report.source_body_reads, 2);
    assert_eq!(report.max_resident_bodies, 1);
    assert_eq!(report.generation_after, report.generation_before + 1);
    for value in values {
        assert_value(&mut store, value);
    }
    let publications = publication_names(&root);
    assert_eq!(publications.0.len(), 1);
    assert_eq!(publications.1.len(), 1);

    let authority = store.physical_authority().unwrap();
    let second = store
        .repack_structural(
            options,
            no_content_generation(),
            None,
            authority,
            no_metadata(&mut refuse_loose),
        )
        .unwrap();
    assert!(second.no_op);
    assert_eq!(second.generation_before, second.generation_after);
    drop(store);

    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    for value in values {
        assert_value(&mut reopened, value);
    }
}

#[test]
fn repack_rejects_fabricated_content_generation_authority() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let value = record(b"content must not disappear for a fabricated token");
    let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
    store.put_records(&[value]).unwrap();
    let generation = wheat_core::PhysicalContentGeneration {
        generation: 1,
        manifest: [0x42; 32],
    };
    assert!(matches!(
        store.repack_structural(
            repack_options(),
            generation,
            None,
            store.physical_authority().unwrap(),
            no_metadata(&mut refuse_loose),
        ),
        Err(CatalogError::Corrupt(_))
    ));
    assert_value(&mut store, value);
}

#[test]
fn repack_rejects_validated_inventory_missing_segment_content() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let value = record(b"coverage proof must include every segment content ID");
    let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
    store.put_records(&[value]).unwrap();
    let manifest = crate::ContentGenerationManifest {
        generation: 1,
        entries: Vec::new(),
        content_fingerprint: *blake3::hash(b"content").as_bytes(),
        manifest_digest: [0; 32],
    };
    let generation = wheat_core::PhysicalContentGeneration {
        generation: 1,
        manifest: [0x42; 32],
    };
    assert!(matches!(
        store.repack_structural(
            repack_options(),
            generation,
            Some(ValidatedContentGeneration::after_pack_verification(
                generation, &manifest,
            )),
            store.physical_authority().unwrap(),
            no_metadata(&mut refuse_loose),
        ),
        Err(CatalogError::Corrupt(_))
    ));
    assert_value(&mut store, value);
}

#[test]
fn ordinary_publication_after_repack_preserves_both_generations() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let first = record(b"first generation");
    let second = record(b"later ordinary publication");
    let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
    store.put_records(&[first]).unwrap();
    repack(&mut store).unwrap();
    store.put_records(&[second]).unwrap();
    drop(store);

    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_value(&mut reopened, first);
    assert_value(&mut reopened, second);
}

#[test]
fn interrupted_repack_recovers_old_or_new_authority() {
    for failpoint in [RepackFailpoint::AfterIntent, RepackFailpoint::AfterHead] {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        let values = [record(b"recover one"), record(b"recover two")];
        let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        store.put_records(&values).unwrap();
        let head_before = fs::read(root.join("catalog.head")).unwrap();
        store.test_set_repack_failpoint(failpoint);
        assert!(repack(&mut store).is_err());
        drop(store);

        let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
        for value in values {
            assert_value(&mut reopened, value);
        }
        assert!(!root.join("repack.intent").exists());
        assert_eq!(
            fs::read(root.join("catalog.head")).unwrap() == head_before,
            failpoint == RepackFailpoint::AfterIntent
        );
    }
}

#[cfg(test)]
#[path = "catalog_publication_tests.rs"]
mod publication_tests;

#[test]
fn repack_rollback_resumes_after_replacement_or_snapshot_was_removed() {
    // These are the durable namespace states left by prior rollback attempts;
    // some files can be absent even though the original intent remains.
    for missing_snapshot in [false, true] {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        let values = [
            record(b"resume first"),
            record(b"resume second"),
            record(b"resume third"),
        ];
        let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        store.put_records(&values).unwrap();
        let retained = publication_names(&root);
        let head_before = fs::read(root.join("catalog.head")).unwrap();
        store.test_set_repack_failpoint(RepackFailpoint::AfterIntent);
        assert!(repack(&mut store).is_err());
        drop(store);

        let staged = publication_names(&root);
        let mut replacements = staged.0.iter().filter(|name| !retained.0.contains(name));
        let first = replacements.next().unwrap();
        assert!(replacements.clone().next().is_some());
        fs::remove_file(root.join("segments").join(first)).unwrap();
        if missing_snapshot {
            for name in replacements {
                fs::remove_file(root.join("segments").join(name)).unwrap();
            }
            let snapshot = staged
                .1
                .iter()
                .find(|name| !retained.1.contains(name))
                .unwrap();
            fs::remove_file(root.join("catalog").join(snapshot)).unwrap();
        }

        for _ in 0..2 {
            let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
            for value in values {
                assert_value(&mut reopened, value);
            }
            assert_eq!(publication_names(&root), retained);
            assert_eq!(fs::read(root.join("catalog.head")).unwrap(), head_before);
            assert!(!root.join("repack.intent").exists());
        }
    }
}

#[test]
fn repack_rollback_survives_repeated_process_exit_at_each_boundary() {
    use std::process::Command;

    const CHILD_TEST: &str =
        "packed::catalog_tests::repack_rollback_survives_repeated_process_exit_at_each_boundary";
    const CHILD: &str = "WHEAT_TEST_REPACK_RECOVERY_STEP";
    const ROOT: &str = "WHEAT_TEST_REPACK_RECOVERY_ROOT";
    if let Some(step) = std::env::var_os(CHILD) {
        let step = step.into_string().unwrap().leak();
        CATALOG_RECOVERY_TEST.with(|test| test.set(Some(step)));
        let root = std::env::var_os(ROOT).unwrap();
        let mut store = PackedCatalog::open(root, crate::Durability::Durable).unwrap();
        if step == "catalog-head-replaced" {
            repack(&mut store).unwrap();
        }
        panic!("did not reach recovery cut {step}");
    }

    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let values = [
        record(b"resume first"),
        record(b"resume second"),
        record(b"resume third"),
    ];
    let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
    store.put_records(&values).unwrap();
    let retained = publication_names(&root);
    let old_head = fs::read(root.join("catalog.head")).unwrap();
    store.test_set_repack_failpoint(RepackFailpoint::AfterIntent);
    assert!(repack(&mut store).is_err());
    drop(store);
    let staged = publication_names(&root);
    let replacements = staged
        .0
        .iter()
        .filter(|name| !retained.0.contains(name))
        .count();
    assert!(replacements >= 2);
    let cut = |step| {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD_TEST, "--nocapture"])
            .env(CHILD, step)
            .env(ROOT, &root)
            .output()
            .unwrap();
        assert_eq!(
            child.status.code(),
            Some(71),
            "cut {step}: {}",
            String::from_utf8_lossy(&child.stderr)
        );
    };
    for _ in 0..replacements {
        cut("segment-unlinked");
    }
    for step in [
        "segments-durable",
        "snapshot-unlinked",
        "before-intent-unlink",
        "intent-unlinked",
    ] {
        cut(step);
    }
    for _ in 0..2 {
        let mut store = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
        for value in values {
            assert_value(&mut store, value);
        }
        assert_eq!(publication_names(&root), retained);
        assert!(!root.join("repack.intent").exists());
        assert_eq!(fs::read(root.join("catalog.head")).unwrap(), old_head);
    }

    cut("catalog-head-replaced");
    let new_head = fs::read(root.join("catalog.head")).unwrap();
    assert_ne!(new_head, old_head);
    cut("intent-unlinked");
    for _ in 0..2 {
        let mut store = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
        for value in values {
            assert_value(&mut store, value);
        }
        assert_eq!(publication_names(&root).1.len(), 1);
        assert!(!root.join("repack.intent").exists());
        assert_eq!(fs::read(root.join("catalog.head")).unwrap(), new_head);
    }
}

#[test]
fn repack_inventory_limit_fails_before_publication() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let values = [record(b"limit one"), record(b"limit two")];
    let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
    store.put_records(&values).unwrap();
    let head_before = fs::read(root.join("catalog.head")).unwrap();
    let authority = store.physical_authority().unwrap();
    assert!(matches!(
        store.repack_structural(
            CatalogRepackOptions {
                max_records: 1,
                target_segment_bytes: 32,
            },
            no_content_generation(),
            None,
            authority,
            no_metadata(&mut refuse_loose),
        ),
        Err(CatalogError::RepackInventoryLimit { limit: 1 })
    ));
    assert_eq!(fs::read(root.join("catalog.head")).unwrap(), head_before);
}

fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn write_catalog_snapshot(
    directory: &std::path::Path,
    snapshot: &wheat_core::PhysicalCatalogSnapshot,
) -> [u8; 32] {
    let encoded = wheat_core::encode_physical_catalog_snapshot(snapshot).unwrap();
    let digest = *blake3::hash(&encoded).as_bytes();
    fs::write(
        directory.join(format!(
            "{}-{}.catalog",
            snapshot.generation,
            lower_hex(&digest)
        )),
        encoded,
    )
    .unwrap();
    digest
}

/// The authoritative snapshot. Superseded snapshots are removed as soon as a
/// new head is durable, so exactly one catalog publication must remain.
fn head_snapshot(root: &std::path::Path) -> wheat_core::PhysicalCatalogSnapshot {
    let catalogs = publication_names(root).1;
    assert_eq!(catalogs.len(), 1, "{catalogs:?}");
    wheat_core::decode_physical_catalog_snapshot(
        &fs::read(root.join("catalog").join(&catalogs[0])).unwrap(),
    )
    .unwrap()
}

fn publication_names(root: &std::path::Path) -> (Vec<String>, Vec<String>) {
    let names = |directory: &str| {
        let mut names = fs::read_dir(root.join(directory))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    (names("segments"), names("catalog"))
}

#[test]
fn deferred_many_tiny_batches_read_through_and_finalize_one_tail_on_close() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let values = [
        record(b"deferred one"),
        record(b"deferred two"),
        record(b"deferred three"),
    ];
    let mut store =
        PackedCatalog::create_test(&root, crate::Durability::Deferred, 1024 * 1024).unwrap();
    for (index, value) in values.into_iter().enumerate() {
        store.put_records(&[value]).unwrap();
        assert_eq!(store.test_locator_rows(), (index + 1) as u64);
        assert_value(&mut store, value);
    }
    store.put_records(&values).unwrap();
    assert_eq!(store.test_locator_rows(), 3);
    assert_eq!(store.test_counts().unwrap(), (3, 2, 0));
    assert_eq!(fs::read_dir(root.join("catalog")).unwrap().count(), 0);
    store.close().unwrap();
    assert_eq!(fs::read_dir(root.join("segments")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(root.join("catalog")).unwrap().count(), 1);

    let mut reopened = PackedCatalog::open(&root, crate::Durability::Deferred).unwrap();
    assert_eq!(reopened.test_locator_rows(), 3);
    assert_eq!(reopened.test_checkpoint_locator_rows().unwrap(), 3);
    for value in values {
        assert_value(&mut reopened, value);
    }
}

#[test]
fn deferred_rollover_publishes_full_packs_and_close_publishes_final_tail() {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let values = [
        record(b"roll one"),
        record(b"roll two"),
        record(b"roll three"),
    ];
    let mut store = PackedCatalog::create_test(&root, crate::Durability::Deferred, 1).unwrap();
    for value in values {
        store.put_records(&[value]).unwrap();
        assert_value(&mut store, value);
    }
    // A published pack: close() renames the mutable `bulk-` tail.
    let first_pack = root.join("segments").join(
        publication_names(&root)
            .0
            .into_iter()
            .find(|name| !name.starts_with("bulk-"))
            .unwrap(),
    );
    #[cfg(unix)]
    let first_pack_inode = fs::metadata(&first_pack).unwrap().ino();
    let first_pack_bytes = fs::read(&first_pack).unwrap();
    // Each following append rolls the preceding pack; the last remains mutable.
    assert_eq!(head_snapshot(&root).segments.len(), 2);
    store.close().unwrap();
    assert_eq!(fs::read_dir(root.join("segments")).unwrap().count(), 3);
    assert_eq!(head_snapshot(&root).segments.len(), 3);
    #[cfg(unix)]
    assert_eq!(fs::metadata(&first_pack).unwrap().ino(), first_pack_inode);
    assert_eq!(fs::read(&first_pack).unwrap(), first_pack_bytes);
}

#[test]
fn a_finalized_bulk_pack_locates_its_block_records_without_a_rebuild() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    // Small enough to be stored in a compressed block.
    let history: Vec<_> = (1..=8).map(test_content_map_root).collect();
    let records = metadata_records(&history);
    assert!(
        records
            .iter()
            .all(|record| record.bytes.len() < crate::codec::RAW_THRESHOLD)
    );
    let mut store =
        PackedCatalog::create_test(&root, crate::Durability::Deferred, 1024 * 1024).unwrap();
    store.put_records(&records).unwrap();
    store.finalize_bulk().unwrap();
    // A rebuild deletes every locator row, which this makes fail.
    store
        .test_reject_locator_rewrite(records[0].digest)
        .unwrap();
    for record in &records {
        let payload = store
            .get(super::segment::METADATA_NAMESPACE, record.digest)
            .unwrap()
            .unwrap();
        assert_eq!(
            kind_and_bytes(payload),
            (record.kind, record.bytes.to_vec())
        );
    }
}

#[test]
fn compressed_records_use_stored_bytes_for_rollover_and_logical_read_limits() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let first_bytes = vec![b'a'; 8 * 1024];
    let second_bytes = vec![b'b'; 8 * 1024];
    let values = [record(&first_bytes), record(&second_bytes)];
    let stored = crate::codec::prepare(&first_bytes).unwrap().bytes.len() as u64;
    assert!(stored < first_bytes.len() as u64);

    let mut store = PackedCatalog::create_with_test_limits(
        &root,
        crate::Durability::Durable,
        u64::MAX,
        100,
        stored * 2,
    )
    .unwrap();
    store.put_records(&values).unwrap();
    assert_eq!(store.test_counts().unwrap().0, 2);
    assert!(matches!(
        store.get_bounded(CONTENT_NAMESPACE, values[0].digest, first_bytes.len() - 1),
        Err(CatalogError::Segment(SegmentError::ReadLimit { minimum }))
            if minimum == first_bytes.len()
    ));
    assert_value(&mut store, values[0]);
    assert_value(&mut store, values[1]);
}

#[test]
fn deferred_duplicate_is_idempotent_and_conflict_is_rejected() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let original = record(b"same digest authority");
    let conflicting = CheckedRecord::unchecked(SegmentRecord {
        bytes: b"different bytes",
        ..original.record()
    });
    let mut store = PackedCatalog::create_test(
        &root,
        crate::Durability::Deferred,
        DEFAULT_ACTIVE_TARGET_BYTES,
    )
    .unwrap();
    store.put_records(&[original, original]).unwrap();
    assert_eq!(store.test_counts().unwrap().0, 1);
    assert!(matches!(
        store.put_records(&[conflicting]),
        Err(CatalogError::Corrupt(
            "existing key differs from proposed bytes"
        ))
    ));
}

#[test]
fn active_appends_reopen_without_immutable_catalog_generations_and_lock_excludes_writers() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let values = [record(b"first"), record(b"second"), record(b"third")];
    {
        let mut store = PackedCatalog::create_test(
            &root,
            crate::Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        assert!(matches!(
            PackedCatalog::open(&root, crate::Durability::Durable),
            Err(CatalogError::Busy)
        ));
        for value in values {
            store.put_records(&[value]).unwrap();
        }
        assert_eq!(store.test_counts().unwrap(), (3, 1, 0));
    }
    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    for value in values {
        assert_value(&mut reopened, value);
    }
    assert_eq!(reopened.test_counts().unwrap(), (3, 1, 0));
}

#[test]
fn active_locator_append_does_not_rewrite_existing_rows() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let first = record(b"stable locator row");
    let second = record(b"new locator row");
    let mut store = PackedCatalog::create_test(
        &root,
        crate::Durability::Durable,
        DEFAULT_ACTIVE_TARGET_BYTES,
    )
    .unwrap();
    store.put_records(&[first]).unwrap();
    store.test_reject_locator_rewrite(first.digest).unwrap();
    store.put_records(&[second]).unwrap();
    assert_value(&mut store, first);
    assert_value(&mut store, second);
}

#[test]
fn immutable_only_store_is_preserved_and_gains_an_active_pack() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let old = record(b"immutable only");
    {
        let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        store.put_records(&[old]).unwrap();
        assert_eq!(store.test_counts().unwrap(), (1, 2, 1));
    }
    fs::remove_file(root.join("active.segment")).unwrap();
    // On Darwin an established store's locator may contain authoritative
    // namespace intents; losing it is tested separately as a refusal.
    #[cfg(not(target_os = "macos"))]
    fs::remove_file(root.join(LOCATOR_FILE)).unwrap();

    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_value(&mut reopened, old);
    assert!(root.join("active.segment").exists());
}

/// Ancestor syncs and locator checks `run` made.
fn syncs_and_checks<T>(run: impl FnOnce() -> T) -> (T, (usize, usize)) {
    let before = (TEST_ANCESTOR_SYNCS.get(), TEST_LOCATOR_CHECKS.get());
    let value = run();
    let after = (TEST_ANCESTOR_SYNCS.get(), TEST_LOCATOR_CHECKS.get());
    (value, (after.0 - before.0, after.1 - before.1))
}

#[test]
fn an_open_after_a_clean_end_syncs_only_before_its_first_write() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let marker = root.join(SESSION_FILE);
    // A new store's directories are synced at once.
    let (store, counts) = syncs_and_checks(|| {
        PackedCatalog::create_test(
            &root,
            crate::Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap()
    });
    assert_eq!(counts, (1, 0));
    assert!(marker.exists());
    store.close().unwrap();
    assert!(!marker.exists());

    let (mut store, counts) =
        syncs_and_checks(|| PackedCatalog::open(&root, crate::Durability::Durable).unwrap());
    assert_eq!(counts, (0, 0), "a read-only open syncs and checks nothing");
    let value = record(b"first write");
    let (_, counts) = syncs_and_checks(|| store.get(CONTENT_NAMESPACE, value.digest).unwrap());
    assert_eq!(counts, (0, 0));
    let (_, counts) = syncs_and_checks(|| store.put_records(&[value]).unwrap());
    assert_eq!(counts, (1, 0), "the first write syncs the directories");
    let (_, counts) = syncs_and_checks(|| store.put_records(&[record(b"second")]).unwrap());
    assert_eq!(counts, (0, 0), "once");
    // Dropped without `close`, as a command does: still a clean end.
    drop(store);
    assert!(!marker.exists());
}

#[test]
fn an_open_after_an_unclean_end_checks_the_locator_and_syncs_at_once() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let value = record(b"before the crash");
    {
        let mut store = PackedCatalog::create_test(
            &root,
            crate::Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        store.put_records(&[value]).unwrap();
    }
    // What a process killed while it had the catalog open leaves.
    fs::write(root.join(SESSION_FILE), b"").unwrap();
    let (mut store, counts) =
        syncs_and_checks(|| PackedCatalog::open(&root, crate::Durability::Durable).unwrap());
    assert_eq!(counts, (1, 1));
    assert_value(&mut store, value);
    drop(store);
    let (_, counts) =
        syncs_and_checks(|| PackedCatalog::open(&root, crate::Durability::Durable).unwrap());
    assert_eq!(counts, (0, 0), "the checked open ended cleanly");
}

#[test]
fn locator_recovery_distinguishes_derived_rows_from_lost_pending_authority() {
    for mode in 0..4 {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        let value = record(match mode {
            0 => b"missing",
            1 => b"corrupt",
            2 => b"stale",
            _ => b"old schema",
        });
        {
            let mut store = PackedCatalog::create_test(
                &root,
                crate::Durability::Durable,
                DEFAULT_ACTIVE_TARGET_BYTES,
            )
            .unwrap();
            store.put_records(&[value]).unwrap();
        }
        let locator = root.join(LOCATOR_FILE);
        match mode {
            0 => fs::remove_file(&locator).unwrap(),
            1 => fs::write(&locator, b"not sqlite").unwrap(),
            2 => {
                let connection = Connection::open(&locator).unwrap();
                connection.execute("DELETE FROM locator", []).unwrap();
                connection
                    .execute("UPDATE checkpoint SET active_generation=99", [])
                    .unwrap();
            }
            _ => {
                let connection = Connection::open(&locator).unwrap();
                connection.pragma_update(None, "user_version", 1).unwrap();
            }
        }
        if cfg!(target_os = "macos") && mode != 2 {
            let before = fs::read(&locator).ok();
            assert!(PackedCatalog::open(&root, crate::Durability::Durable).is_err());
            assert_eq!(fs::read(&locator).ok(), before);
            assert!(!root.join(SESSION_FILE).exists());
        } else {
            let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
            assert_value(&mut reopened, value);
            assert_eq!(reopened.test_counts().unwrap(), (1, 1, 0));
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn unsafe_locator_entries_are_rejected_without_resetting_the_locator() {
    use std::{
        ffi::CString,
        io,
        os::unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, symlink},
        },
    };

    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("sentinel");
    fs::write(&sentinel, b"outside the catalog").unwrap();
    let missing = outside.path().join("missing");
    for suffix in ["", "-journal", "-wal", "-shm"] {
        for kind in ["symlink", "dangling", "hard link", "directory", "fifo"] {
            let root_parent = tempfile::tempdir().unwrap();
            let root = root_parent.path().join("packed");
            PackedCatalog::create_test(
                &root,
                crate::Durability::Deferred,
                DEFAULT_ACTIVE_TARGET_BYTES,
            )
            .unwrap()
            .close()
            .unwrap();
            let locator = root.join(LOCATOR_FILE);
            // If the bad entry is a sidecar, the corrupt main file would
            // ordinarily trigger recovery, even if SQLite ignored the sidecar.
            let entry = root.join(format!("{LOCATOR_FILE}{suffix}"));
            if suffix.is_empty() {
                fs::remove_file(&locator).unwrap();
            } else {
                fs::write(&locator, b"not sqlite").unwrap();
            }
            match kind {
                "symlink" => symlink(&sentinel, &entry).unwrap(),
                "dangling" => symlink(&missing, &entry).unwrap(),
                "hard link" => fs::hard_link(&sentinel, &entry).unwrap(),
                "directory" => fs::create_dir(&entry).unwrap(),
                "fifo" => {
                    let path = CString::new(entry.as_os_str().as_bytes()).unwrap();
                    // SAFETY: the path is a live, NUL-terminated string and names
                    // an unused leaf in this test's temporary directory.
                    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                }
                _ => unreachable!(),
            }
            let before = fs::symlink_metadata(&entry).unwrap();
            let result = PackedCatalog::open(&root, crate::Durability::Deferred);
            assert!(
                matches!(result, Err(CatalogError::Io(ref error)) if error.kind() == io::ErrorKind::InvalidData),
                "expected rejection of {kind} at {entry:?}"
            );
            let after = fs::symlink_metadata(&entry).unwrap();
            assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
            if !suffix.is_empty() {
                assert_eq!(fs::read(&locator).unwrap(), b"not sqlite");
            }
            assert_eq!(fs::read(&sentinel).unwrap(), b"outside the catalog");
            assert!(!missing.exists());
        }
    }
}

#[test]
fn locator_reopens_with_regular_sidecars_and_ignores_non_sidecar_names() {
    use rusqlite::ffi;

    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let value = record(b"locator with a persistent WAL");
    {
        let mut store = PackedCatalog::create_test(
            &root,
            crate::Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        store.put_records(&[value]).unwrap();
        store.close().unwrap();
    }
    let locator = root.join(LOCATOR_FILE);
    let connection = Connection::open(&locator).unwrap();
    let mut persist: std::ffi::c_int = 1;
    // SAFETY: PERSIST_WAL accepts a writable int and does not retain its address.
    let result = unsafe {
        ffi::sqlite3_file_control(
            connection.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_PERSIST_WAL,
            std::ptr::from_mut(&mut persist).cast(),
        )
    };
    assert_eq!(result, ffi::SQLITE_OK);
    // Commit into the WAL, leaving the checkpoint and locator rows unchanged.
    connection
        .execute("CREATE TABLE wal_probe (n INT)", [])
        .unwrap();
    drop(connection);
    assert!(root.join(format!("{LOCATOR_FILE}-wal")).is_file());
    assert!(root.join(format!("{LOCATOR_FILE}-shm")).is_file());
    let similar = root.join(format!("{LOCATOR_FILE}-wal-extra"));
    fs::create_dir(&similar).unwrap();
    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_value(&mut reopened, value);
    reopened.close().unwrap();
    // The probe survives reopening; transparent reset would have dropped it.
    Connection::open(locator)
        .unwrap()
        .execute("INSERT INTO wal_probe VALUES (1)", [])
        .unwrap();
    assert!(similar.is_dir());
}

#[test]
fn same_checkpoint_missing_locator_row_is_rebuilt_on_reopen() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let value = record(b"deleted locator row");
    {
        let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        store.put_records(&[value]).unwrap();
    }
    let connection = Connection::open(root.join(LOCATOR_FILE)).unwrap();
    connection
        .execute(
            "DELETE FROM locator WHERE digest=?1",
            [value.digest.as_slice()],
        )
        .unwrap();
    drop(connection);

    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_eq!(reopened.test_sealed_authentications(), 1);
    assert_value(&mut reopened, value);
    assert_value(&mut reopened, value);
    assert!(
        reopened
            .get(CONTENT_NAMESPACE, [0x5a; 32])
            .unwrap()
            .is_none()
    );
    assert_eq!(reopened.test_sealed_authentications(), 1);
    assert_eq!(reopened.test_counts().unwrap().0, 1);
}

/// Only a durable store syncs its loose-file rows, so a rebuilt index keeps them
/// for a durable store and lists the directories again for a deferred one.
#[test]
fn a_rebuilt_index_keeps_loose_rows_only_when_they_were_synced() {
    for (durability, kept) in [
        (crate::Durability::Durable, true),
        (crate::Durability::Deferred, false),
    ] {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        {
            let mut store =
                PackedCatalog::create_test(&root, durability, DEFAULT_ACTIVE_TARGET_BYTES).unwrap();
            store.put_records(&[record(b"indexed")]).unwrap();
            store
                .record_loose(&[(LooseKind::Object, [7; 32], 12)])
                .unwrap();
            assert!(store.loose_recorded().unwrap());
            store.close().unwrap();
        }
        let connection = Connection::open(root.join(LOCATOR_FILE)).unwrap();
        connection
            .execute(
                "UPDATE checkpoint SET locator_count=locator_count+1 WHERE singleton=1",
                [],
            )
            .unwrap();
        drop(connection);

        let reopened = PackedCatalog::open(&root, durability).unwrap();
        assert_eq!(reopened.loose_recorded().unwrap(), kept, "{durability:?}");
    }
}

#[test]
fn an_append_a_crash_cut_short_is_dropped_and_unindexed_on_reopen() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let old = record(b"published");
    let attempted = record(b"cut short");
    let active = root.join("active.segment");
    let durable_length;
    {
        let mut store = PackedCatalog::create_test(
            &root,
            crate::Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        store.put_records(&[old]).unwrap();
        durable_length = fs::metadata(&active).unwrap().len();
        store.put_records(&[attempted]).unwrap();
    }
    // The locator indexed the append, but its frame never fully reached the disk.
    let length = fs::metadata(&active).unwrap().len();
    fs::OpenOptions::new()
        .write(true)
        .open(&active)
        .unwrap()
        .set_len(length - 10)
        .unwrap();

    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_value(&mut reopened, old);
    assert!(
        reopened
            .get(CONTENT_NAMESPACE, attempted.digest)
            .unwrap()
            .is_none()
    );
    assert_eq!(reopened.test_counts().unwrap(), (1, 1, 0));
    assert_eq!(fs::metadata(&active).unwrap().len(), durable_length);
    reopened.put_records(&[attempted]).unwrap();
    assert_value(&mut reopened, attempted);
}

#[test]
fn a_damaged_active_frame_is_rejected_before_the_locator_is_trusted() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let damaged = record(b"first frame");
    let active = root.join("active.segment");
    let damaged_at;
    {
        let mut store = PackedCatalog::create_test(
            &root,
            crate::Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        store.put_records(&[damaged]).unwrap();
        damaged_at = fs::metadata(&active).unwrap().len() - 40;
        store.put_records(&[record(b"second frame")]).unwrap();
    }
    let mut bytes = fs::read(&active).unwrap();
    bytes[damaged_at as usize] ^= 0x55;
    fs::write(&active, bytes).unwrap();
    assert!(matches!(
        PackedCatalog::open(&root, crate::Durability::Durable),
        Err(CatalogError::Active(ActiveError::Corrupt(_)))
    ));
}

#[test]
fn durable_post_mutation_errors_poison_and_recover_without_retry_ambiguity() {
    for failpoint in [AppendFailpoint::Sync, AppendFailpoint::Synced] {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        let attempted = record(b"durable attempted append");
        let later = record(b"durable later append");
        {
            let mut store = PackedCatalog::create_test(
                &root,
                crate::Durability::Durable,
                DEFAULT_ACTIVE_TARGET_BYTES,
            )
            .unwrap();
            store.test_set_append_failpoint(failpoint);
            assert!(store.put_records(&[attempted]).is_err());
            assert!(matches!(
                store.put_records(&[later]),
                Err(CatalogError::Poisoned)
            ));
        }
        let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
        let present = reopened
            .get(CONTENT_NAMESPACE, attempted.digest)
            .unwrap()
            .is_some();
        // A frame whose sync failed is truncated; a synced one is indexed on reopen.
        assert_eq!(present, failpoint == AppendFailpoint::Synced);
        reopened.put_records(&[attempted]).unwrap();
        assert_value(&mut reopened, attempted);
    }
}

#[test]
fn deferred_index_failure_cannot_publish_unindexed_object() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let attempted = record(b"deferred unindexed append");
    let later = record(b"deferred later append");
    {
        let mut store = PackedCatalog::create_test(
            &root,
            crate::Durability::Deferred,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        store.test_set_deferred_failpoint(DeferredFailpoint::IndexCommit);
        assert!(store.put_records(&[attempted]).is_err());
        assert!(matches!(
            store.put_records(&[later]),
            Err(CatalogError::Poisoned)
        ));
        assert!(matches!(store.finalize_bulk(), Err(CatalogError::Poisoned)));
    }
    let mut reopened = PackedCatalog::open(&root, crate::Durability::Deferred).unwrap();
    assert!(
        reopened
            .get(CONTENT_NAMESPACE, attempted.digest)
            .unwrap()
            .is_none()
    );
    reopened.put_records(&[attempted]).unwrap();
    reopened.close().unwrap();
    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_value(&mut reopened, attempted);
}

#[test]
fn deferred_post_authority_error_poisoned_handle_recovers_published_object() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let attempted = record(b"deferred published append");
    let later = record(b"deferred must reopen");
    {
        let mut store = PackedCatalog::create_test(
            &root,
            crate::Durability::Deferred,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        store.put_records(&[attempted]).unwrap();
        store.test_set_deferred_failpoint(DeferredFailpoint::AfterCatalogHead);
        assert!(store.finalize_bulk().is_err());
        assert!(matches!(
            store.put_records(&[later]),
            Err(CatalogError::Poisoned)
        ));
    }
    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_value(&mut reopened, attempted);
    assert!(
        reopened
            .get(CONTENT_NAMESPACE, later.digest)
            .unwrap()
            .is_none()
    );
}

#[test]
fn seal_errors_after_authority_publication_poison_writer_and_recover_on_reopen() {
    for failpoint in [
        SealFailpoint::SqliteAfterHead,
        SealFailpoint::DuringRetirement,
    ] {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        let sealed = record(b"published before returned seal error");
        let later = record(b"must not mutate published inode");
        {
            let mut store =
                PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
            store.test_set_seal_failpoint(failpoint);
            assert!(store.put_records(&[sealed]).is_err());
            // Reads remain pinned to authenticated active/sealed readers even
            // though this writer may no longer append until recovery.
            assert_value(&mut store, sealed);
            assert!(matches!(
                store.put_records(&[later]),
                Err(CatalogError::Poisoned)
            ));
        }
        let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
        assert_value(&mut reopened, sealed);
        assert!(
            reopened
                .get(CONTENT_NAMESPACE, later.digest)
                .unwrap()
                .is_none()
        );
        reopened.put_records(&[later]).unwrap();
        assert_value(&mut reopened, later);
    }
}

/// How many records each sealed segment holds, in catalog order.
fn sealed_record_counts(store: &mut PackedCatalog) -> Vec<usize> {
    store
        .sealed_segment_ids()
        .unwrap()
        .into_iter()
        .map(|segment| store.sealed_records(segment).unwrap().len())
        .collect()
}

#[test]
fn a_log_sealed_before_a_crash_in_retirement_is_retired_on_open_not_sealed_again() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let sealed = [record(b"sealed once"), record(b"and only once")];
    let later = record(b"appended after recovery");
    {
        let mut store =
            PackedCatalog::create_test(&root, crate::Durability::Durable, u64::MAX).unwrap();
        store.put_records(&sealed).unwrap();
    }
    {
        // The next put seals the two-record log first, and fails retiring it.
        let mut store =
            PackedCatalog::open_with_test_threshold(&root, crate::Durability::Durable, 1).unwrap();
        store.test_set_seal_failpoint(SealFailpoint::DuringRetirement);
        assert!(store.put_records(&[record(b"triggers the seal")]).is_err());
    }

    let mut reopened =
        PackedCatalog::open_with_test_threshold(&root, crate::Durability::Durable, 1).unwrap();
    assert_eq!(
        reopened.physical_authority().unwrap().active.object_count,
        0
    );
    assert_eq!(sealed_record_counts(&mut reopened), [2]);
    for value in sealed {
        assert_value(&mut reopened, value);
    }

    // The next seal holds only what came after; before the fix it sealed the
    // retired log's records a second time.
    reopened.put_records(&[later]).unwrap();
    assert_eq!(sealed_record_counts(&mut reopened), [2, 1]);
    for value in sealed.into_iter().chain([later]) {
        assert_value(&mut reopened, value);
    }
}

#[test]
fn active_log_recovers_across_repeated_process_exits() {
    use std::{io::Write, process::Command};

    const TEST: &str = "packed::catalog_tests::active_log_recovers_across_repeated_process_exits";
    const STEP: &str = "WHEAT_TEST_ACTIVE_RECOVERY_STEP";
    const ROOT: &str = "WHEAT_TEST_ACTIVE_RECOVERY_ROOT";
    if let Ok(step) = std::env::var(STEP) {
        let step = step.leak();
        CATALOG_RECOVERY_TEST.with(|test| test.set(Some(step)));
        let root = std::env::var_os(ROOT).unwrap();
        let _store = PackedCatalog::open(root, crate::Durability::Durable).unwrap();
        panic!("did not reach recovery cut {step}");
    }

    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let cut = |step| {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(STEP, step)
            .env(ROOT, &root)
            .output()
            .unwrap();
        assert_eq!(
            child.status.code(),
            Some(71),
            "cut {step}: {}",
            String::from_utf8_lossy(&child.stderr)
        );
    };
    let durable = crate::Durability::Durable;
    let log = root.join(ACTIVE_FILE);
    // Establish the locator through the normal writer. The intentional damage
    // is to the active file only, not unrelated locator provenance.
    PackedCatalog::create_test(&root, durable, DEFAULT_ACTIVE_TARGET_BYTES)
        .unwrap()
        .close()
        .unwrap();
    fs::write(&log, [0; 4]).unwrap();
    cut("active-unwritten-unlinked");
    cut("active-created");

    let sealed = [
        record(b"active recovery one"),
        record(b"active recovery two"),
    ];
    let tail = record(b"active recovery after retirement");
    {
        let mut catalog =
            PackedCatalog::open_with_test_threshold(&root, durable, u64::MAX).unwrap();
        catalog.put_records(&sealed).unwrap();
    }
    let len = fs::metadata(&log).unwrap().len();
    fs::OpenOptions::new()
        .append(true)
        .open(&log)
        .unwrap()
        .write_all(&[0; 7])
        .unwrap();
    cut("active-truncated");
    assert_eq!(fs::metadata(&log).unwrap().len(), len);
    {
        let mut catalog = PackedCatalog::open_with_test_threshold(&root, durable, 1).unwrap();
        for record in sealed {
            assert_value(&mut catalog, record);
        }
        catalog.test_set_seal_failpoint(SealFailpoint::DuringRetirement);
        assert!(catalog.put_records(&[tail]).is_err());
    }
    for step in [
        "active-retirement-temp-unlinked",
        "active-retirement-temp-created",
        "active-retirement-temp-synced",
        "active-retirement-replaced",
    ] {
        cut(step);
    }
    assert!(!root.join(NEXT_ACTIVE_FILE).exists());
    let mut catalog = PackedCatalog::open_with_test_threshold(&root, durable, 1).unwrap();
    assert_eq!(sealed_record_counts(&mut catalog), [2]);
    assert_eq!(catalog.physical_authority().unwrap().active.object_count, 0);
    catalog.put_records(&[tail]).unwrap();
    assert_eq!(sealed_record_counts(&mut catalog), [2, 1]);
    for record in sealed.into_iter().chain([tail]) {
        assert_value(&mut catalog, record);
    }
}

#[test]
fn a_log_appended_since_its_last_seal_is_kept_on_open() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let sealed = record(b"sealed before");
    let pending = record(b"logged since, as many records as the seal");
    {
        let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        store.put_records(&[sealed]).unwrap();
    }
    {
        let mut store =
            PackedCatalog::open_with_test_threshold(&root, crate::Durability::Durable, u64::MAX)
                .unwrap();
        store.put_records(&[pending]).unwrap();
    }

    let mut reopened =
        PackedCatalog::open_with_test_threshold(&root, crate::Durability::Durable, u64::MAX)
            .unwrap();
    assert_eq!(
        reopened.physical_authority().unwrap().active.object_count,
        1
    );
    assert_eq!(sealed_record_counts(&mut reopened), [1]);
    assert_value(&mut reopened, sealed);
    assert_value(&mut reopened, pending);
}

#[test]
fn an_interrupted_active_creation_recovers_but_a_damaged_log_header_is_rejected() {
    let fresh_parent = tempfile::tempdir().unwrap();
    let fresh = fresh_parent.path().join("packed");
    {
        let _store = PackedCatalog::create_test(
            &fresh,
            crate::Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
    }
    // Creation's header never reached the disk.
    fs::write(fresh.join("active.segment"), [0; 6]).unwrap();
    let mut reopened = PackedCatalog::open(&fresh, crate::Durability::Durable).unwrap();
    let value = record(b"after the recreated log");
    reopened.put_records(&[value]).unwrap();
    assert_value(&mut reopened, value);

    let damaged_parent = tempfile::tempdir().unwrap();
    let damaged = damaged_parent.path().join("packed");
    {
        let mut store = PackedCatalog::create_test(
            &damaged,
            crate::Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        store
            .put_records(&[record(b"behind a damaged header")])
            .unwrap();
    }
    let active = damaged.join("active.segment");
    let mut bytes = fs::read(&active).unwrap();
    bytes[0] ^= 0x55;
    fs::write(&active, bytes).unwrap();
    assert!(PackedCatalog::open(&damaged, crate::Durability::Durable).is_err());
}

#[test]
fn valid_sqlite_semantic_corruption_is_rebuilt_before_read_allocation() {
    for column in ["kind", "offset", "stored_length", "logical_length", "path"] {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        let value = record(b"authoritative payload");
        {
            let mut store = PackedCatalog::create_test(
                &root,
                crate::Durability::Durable,
                DEFAULT_ACTIVE_TARGET_BYTES,
            )
            .unwrap();
            store.put_records(&[value]).unwrap();
        }
        let connection = Connection::open(root.join(LOCATOR_FILE)).unwrap();
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .unwrap();
        match column {
            "kind" => connection
                .execute("UPDATE locator SET kind=42", [])
                .unwrap(),
            "offset" => connection
                .execute("UPDATE locator SET offset=999999", [])
                .unwrap(),
            "stored_length" => connection
                .execute("UPDATE locator SET stored_length=9223372036854775807", [])
                .unwrap(),
            "logical_length" => connection
                .execute("UPDATE locator SET logical_length=9223372036854775807", [])
                .unwrap(),
            "path" => connection
                .execute("UPDATE physical_source SET path='../arbitrary'", [])
                .unwrap(),
            _ => unreachable!(),
        };
        drop(connection);
        let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
        // The checkpoint still matches exactly; get must distrust the remaining
        // valid SQLite and rebuild from authenticated authority once.
        assert_value(&mut reopened, value);
    }
}

#[test]
fn head_discovery_ignores_malformed_and_orphan_higher_generations() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let value = record(b"valid discovered head");
    {
        let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        store.put_records(&[value]).unwrap();
    }
    fs::remove_file(root.join("catalog.head")).unwrap();
    let catalogs = root.join("catalog");
    fs::write(catalogs.join("garbage.catalog"), b"garbage").unwrap();
    fs::write(catalogs.join("01-deadbeef.catalog"), b"garbage").unwrap();
    fs::write(
        catalogs.join("9-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA.catalog"),
        b"garbage",
    )
    .unwrap();
    // A well-formed snapshot whose segment is missing must not win discovery.
    write_catalog_snapshot(
        &catalogs,
        &wheat_core::PhysicalCatalogSnapshot {
            generation: 8,
            segments: vec![wheat_core::PhysicalSegmentDescriptor {
                generation: 8,
                sequence: 0,
                segment: [9; 32],
                stored_length: 123,
            }],
            content: no_content_generation(),
        },
    );

    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_value(&mut reopened, value);
}

#[test]
fn reopen_removes_only_authenticated_canonical_publications_unreachable_from_head() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let value = record(b"authoritative sealed publication");
    {
        let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        store.put_records(&[value]).unwrap();
    }
    let authoritative = publication_names(&root);
    assert_eq!(authoritative.0.len(), 1);
    assert_eq!(authoritative.1.len(), 1);

    let segments = root.join("segments");
    let catalogs = root.join("catalog");
    let segment_bytes = fs::read(segments.join(&authoritative.0[0])).unwrap();
    let catalog_bytes = fs::read(catalogs.join(&authoritative.1[0])).unwrap();
    let authority = wheat_core::decode_physical_catalog_snapshot(&catalog_bytes).unwrap();
    let sealed = authority.segments[0].clone();
    let segment_hex = lower_hex(&sealed.segment);
    for generation in [authority.generation + 1, authority.generation + 2] {
        let orphan_segment = format!("{generation}-0-{segment_hex}.segment");
        fs::write(segments.join(&orphan_segment), &segment_bytes).unwrap();
        write_catalog_snapshot(
            &catalogs,
            &wheat_core::PhysicalCatalogSnapshot {
                generation,
                segments: vec![wheat_core::PhysicalSegmentDescriptor {
                    generation,
                    ..sealed.clone()
                }],
                content: authority.content,
            },
        );
    }
    // Fail closed for names or contents which cannot be proven to be a
    // canonical, authenticated immutable publication.
    fs::write(segments.join("01-deadbeef.segment"), b"preserve").unwrap();
    let two_part_segment = format!("99-{}.segment", "0".repeat(64));
    fs::write(segments.join(&two_part_segment), b"preserve").unwrap();
    let malformed_segment = format!("99-0-{}.segment", "0".repeat(64));
    fs::write(segments.join(&malformed_segment), b"preserve").unwrap();
    fs::write(catalogs.join("garbage.catalog"), b"preserve").unwrap();
    let malformed_catalog = format!("99-{}.catalog", "0".repeat(64));
    fs::write(catalogs.join(&malformed_catalog), b"preserve").unwrap();

    for _ in 0..2 {
        let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
        assert_value(&mut reopened, value);
        drop(reopened);
        let names = publication_names(&root);
        assert_eq!(
            names.0,
            [
                authoritative.0[0].clone(),
                "01-deadbeef.segment".into(),
                malformed_segment.clone(),
                two_part_segment.clone(),
            ]
        );
        assert_eq!(
            names.1,
            [
                authoritative.1[0].clone(),
                malformed_catalog.clone(),
                "garbage.catalog".into(),
            ]
        );
        assert!(root.join("catalog.head").exists());
        assert!(root.join("active.segment").exists());
    }
}

#[test]
fn no_head_initial_state_removes_authenticated_orphan_segment_only() {
    let donor_parent = tempfile::tempdir().unwrap();
    let donor = donor_parent.path().join("packed");
    let value = record(b"orphan segment without catalog publication");
    {
        let mut store = PackedCatalog::create_test(&donor, crate::Durability::Durable, 1).unwrap();
        store.put_records(&[value]).unwrap();
    }
    let donor_segment = fs::read_dir(donor.join("segments"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();

    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    {
        let _store = PackedCatalog::create_test(
            &root,
            crate::Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
    }
    let orphan_path = root.join("segments").join(donor_segment.file_name());
    fs::copy(donor_segment.path(), &orphan_path).unwrap();
    assert!(orphan_path.exists());

    let _reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert!(!orphan_path.exists());
    assert!(root.join("active.segment").exists());
    assert!(root.join("catalog.head").exists());
}

#[test]
fn authoritative_publication_survives_cleanup_after_head_commit() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let first = record(b"first authoritative generation");
    let second = record(b"second authoritative generation");
    {
        let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        store.put_records(&[first]).unwrap();
        store.put_records(&[second]).unwrap();
    }
    let authoritative = publication_names(&root);
    assert_eq!(authoritative.0.len(), 2);
    // Only the head snapshot survives: each seal removes the one it supersedes.
    assert_eq!(authoritative.1.len(), 1);
    assert!(authoritative.1[0].starts_with("1-"));

    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_value(&mut reopened, first);
    assert_value(&mut reopened, second);
    drop(reopened);
    assert_eq!(publication_names(&root), authoritative);
}

#[test]
fn head_discovery_rejects_duplicate_valid_latest_generation() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    // Preserve an admitted locator so the ambiguity reaches head discovery.
    PackedCatalog::create_test(
        &root,
        crate::Durability::Durable,
        DEFAULT_ACTIVE_TARGET_BYTES,
    )
    .unwrap()
    .close()
    .unwrap();
    fs::remove_file(root.join(CATALOG_HEAD_FILE)).unwrap();
    let catalogs = root.join("catalog");
    fs::create_dir_all(&catalogs).unwrap();
    for manifest in [[1; 32], [2; 32]] {
        write_catalog_snapshot(
            &catalogs,
            &wheat_core::PhysicalCatalogSnapshot {
                generation: 0,
                segments: Vec::new(),
                content: wheat_core::PhysicalContentGeneration {
                    generation: 1,
                    manifest,
                },
            },
        );
    }
    assert!(matches!(
        PackedCatalog::open(&root, crate::Durability::Durable),
        Err(CatalogError::Corrupt(
            "multiple valid catalog heads at latest generation"
        ))
    ));
}

#[test]
fn duplicate_heavy_batch_does_not_false_preseal() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let value = record(b"one projected key");
    let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1_000).unwrap();
    let duplicates = vec![value; 100];
    store.put_records(&duplicates).unwrap();
    assert_eq!(store.test_counts().unwrap(), (1, 1, 0));
}

#[test]
fn one_durable_batch_rolls_at_target_count_and_payload_seams() {
    for (target, max_entries, max_payload) in
        [(1, 100, 100), (u64::MAX, 2, 100), (u64::MAX, 100, 3)]
    {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        let values = [record(b"a"), record(b"bb"), record(b"c"), record(b"dd")];
        let mut store = PackedCatalog::create_with_test_limits(
            &root,
            crate::Durability::Durable,
            target,
            max_entries,
            max_payload,
        )
        .unwrap();
        store.put_records(&values).unwrap();
        for value in values {
            assert_value(&mut store, value);
        }
        assert!(fs::read_dir(root.join("segments")).unwrap().count() >= 1);
    }
}

#[test]
fn impossible_record_leaves_prior_active_state_exact_and_usable() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let prior = record(b"old");
    let impossible = record(b"12345");
    let later = record(b"new");
    let mut store =
        PackedCatalog::create_with_test_limits(&root, crate::Durability::Durable, u64::MAX, 10, 4)
            .unwrap();
    store.put_records(&[prior]).unwrap();
    let old_active = fs::read(root.join("active.segment")).unwrap();
    let old_counts = store.test_counts().unwrap();

    assert!(matches!(
        store.put_records(&[later, impossible]),
        Err(CatalogError::Segment(SegmentError::TooLarge))
    ));
    assert_eq!(fs::read(root.join("active.segment")).unwrap(), old_active);
    assert_eq!(store.test_counts().unwrap(), old_counts);
    assert_value(&mut store, prior);
    store.put_records(&[later]).unwrap();
    assert_value(&mut store, later);
}

#[test]
fn deferred_close_failure_does_not_publish_unfinalized_bulk() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let value = record(b"unfinalized");
    let mut store = PackedCatalog::create_test(
        &root,
        crate::Durability::Deferred,
        DEFAULT_ACTIVE_TARGET_BYTES,
    )
    .unwrap();
    store.put_records(&[value]).unwrap();
    store.test_set_close_failpoint(CloseFailpoint::BeforeFinalize);
    assert!(matches!(
        store.close(),
        Err(CatalogError::Corrupt(
            "test failure before deferred bulk finalization"
        ))
    ));
    assert_eq!(fs::read_dir(root.join("catalog")).unwrap().count(), 0);
    let segments: Vec<_> = fs::read_dir(root.join("segments"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(segments.len(), 1);
    assert!(segments[0].starts_with("bulk-"));
}

#[test]
fn threshold_seal_publishes_once_repoints_one_source_and_bounds_counts() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let first = record(b"seal me");
    let second = record(b"remain active");
    {
        let mut store = PackedCatalog::create_test(&root, crate::Durability::Durable, 1).unwrap();
        store.put_records(&[first]).unwrap();
        assert_eq!(store.test_counts().unwrap(), (1, 2, 1));
        store.put_records(&[first]).unwrap();
        assert_eq!(store.test_counts().unwrap(), (1, 2, 1));
    }
    {
        let connection = Connection::open(root.join(LOCATOR_FILE)).unwrap();
        let path: String = connection
            .query_row(
                "SELECT s.path FROM locator l JOIN physical_source s ON s.id=l.source_id WHERE l.digest=?1",
                params![first.digest.as_slice()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(path.starts_with("segments/"));
    }
    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    reopened.put_records(&[second]).unwrap();
    assert_eq!(reopened.test_sealed_authentications(), 1);
    assert_value(&mut reopened, first);
    assert_eq!(reopened.test_sealed_authentications(), 1);
    assert_value(&mut reopened, first);
    assert_eq!(reopened.test_sealed_authentications(), 1);
    assert_value(&mut reopened, second);
    assert_eq!(reopened.test_counts().unwrap(), (2, 2, 1));
    assert_eq!(fs::read_dir(root.join("segments")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(root.join("catalog")).unwrap().count(), 1);
}

#[test]
fn reads_proceed_beside_an_append_and_see_only_published_records() {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    // Long enough that only a read stuck behind the paused append misses it.
    const STUCK: Duration = Duration::from_secs(60);

    for point in [AppendPausePoint::SegmentWritten, AppendPausePoint::Indexed] {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        let sealed = record(b"in a sealed segment");
        let active = record(b"in the active segment");
        let appending = record(b"being appended");
        let absent = record(b"never stored");
        PackedCatalog::create_test(&root, crate::Durability::Durable, 1)
            .unwrap()
            .put_records(&[sealed])
            .unwrap();
        let mut catalog = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
        catalog.put_records(&[active]).unwrap();
        let pause = catalog.test_pause_next_append(point);
        let shared = Arc::new(SharedCatalog::new(catalog));

        let writer = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || shared.put_records(&[appending])
        });
        pause.reached.recv_timeout(STUCK).unwrap();

        let (sender, reads) = mpsc::channel();
        std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                let read = |value: CheckedRecord<'_>| {
                    (
                        shared
                            .get(CONTENT_NAMESPACE, value.digest)
                            .unwrap()
                            .map(kind_and_bytes),
                        shared
                            .logical_length(CONTENT_NAMESPACE, value.digest)
                            .unwrap(),
                    )
                };
                let _ = sender.send([read(sealed), read(active), read(appending), read(absent)]);
            }
        });
        let [sealed_read, active_read, appending_read, absent_read] = reads
            .recv_timeout(STUCK)
            .unwrap_or_else(|_| panic!("reads waited for the append paused at {point:?}"));
        for (value, read) in [(sealed, sealed_read), (active, active_read)] {
            assert_eq!(
                read,
                (
                    Some((value.kind, value.bytes.to_vec())),
                    Some(value.bytes.len() as u64)
                ),
                "{point:?}"
            );
        }
        assert_eq!(appending_read, (None, None), "{point:?}");
        assert_eq!(absent_read, (None, None), "{point:?}");

        pause.resume.send(()).unwrap();
        writer.join().unwrap().unwrap();
        for value in [sealed, active, appending] {
            assert_eq!(
                shared
                    .get(CONTENT_NAMESPACE, value.digest)
                    .unwrap()
                    .map(kind_and_bytes),
                Some((value.kind, value.bytes.to_vec())),
                "{point:?}"
            );
        }
        assert_eq!(shared.get(CONTENT_NAMESPACE, absent.digest).unwrap(), None);
    }
}

/// `count` canonical content-map roots, newest (largest) first; map `k + 1` is
/// map `k` minus one blob, so each older root is a small delta of its successor.
fn content_map_history(count: usize) -> Vec<([u8; 32], Vec<u8>)> {
    (0..count)
        .map(|age| test_content_map_root(200 - age))
        .collect()
}

fn metadata_records(history: &[([u8; 32], Vec<u8>)]) -> Vec<CheckedRecord<'_>> {
    let kind = test_content_map_kind();
    history
        .iter()
        .map(|(digest, bytes)| {
            CheckedRecord::check(SegmentRecord {
                namespace: super::segment::METADATA_NAMESPACE,
                kind,
                digest: *digest,
                bytes,
            })
            .unwrap()
        })
        .collect()
}

/// Every older root deltas against the next newer one.
fn history_bases(
    history: &[([u8; 32], Vec<u8>)],
) -> std::collections::BTreeMap<[u8; 32], [u8; 32]> {
    history
        .windows(2)
        .map(|pair| (pair[1].0, pair[0].0))
        .collect()
}

fn metadata_catalog(root: &std::path::Path, history: &[([u8; 32], Vec<u8>)]) -> PackedCatalog {
    let mut store = PackedCatalog::create_test(root, crate::Durability::Durable, 4).unwrap();
    for record in metadata_records(history) {
        store.put_records(&[record]).unwrap();
    }
    store
}

fn repack_history(
    store: &mut PackedCatalog,
    bases: &std::collections::BTreeMap<[u8; 32], [u8; 32]>,
    target_segment_bytes: u64,
) -> Result<CatalogRepackReport, CatalogError> {
    let authority = store.physical_authority()?;
    store.repack_structural(
        CatalogRepackOptions {
            max_records: 1_000,
            target_segment_bytes,
        },
        no_content_generation(),
        None,
        authority,
        MetadataRepackInput {
            bases,
            loose: &[],
            read_loose: &mut refuse_loose,
        },
    )
}

fn assert_history(store: &mut PackedCatalog, history: &[([u8; 32], Vec<u8>)]) {
    for record in metadata_records(history) {
        assert_eq!(
            store
                .get(super::segment::METADATA_NAMESPACE, record.digest)
                .unwrap()
                .map(kind_and_bytes),
            Some((record.kind, record.bytes.to_vec()))
        );
    }
}

#[test]
fn a_full_segment_cuts_the_chain_and_stores_the_next_record_whole() {
    let history = content_map_history(12);
    let bases = history_bases(&history);

    let uncut_root_parent = tempfile::tempdir().unwrap();
    let uncut_root = uncut_root_parent.path().join("packed");
    let mut uncut = metadata_catalog(&uncut_root, &history);
    let whole_chain = repack_history(&mut uncut, &bases, 1 << 20).unwrap();
    assert_eq!(whole_chain.segments_after, 1);
    assert_eq!(whole_chain.delta_records, 11);
    assert_eq!(whole_chain.max_delta_depth, 11);

    // Room for the stored tip plus one segment's framing bytes, a few dozen-byte
    // deltas: the chain must be cut, and each cut costs one delta. The roots
    // compress, so the target comes from storing the tip alone.
    let tip_root_parent = tempfile::tempdir().unwrap();
    let tip_root = tip_root_parent.path().join("packed");
    let mut tip_only = metadata_catalog(&tip_root, &history[..1]);
    let target = repack_history(&mut tip_only, &history_bases(&history[..1]), 1 << 20)
        .unwrap()
        .physical_bytes_after;
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let mut store = metadata_catalog(&root, &history);
    let report = repack_history(&mut store, &bases, target).unwrap();
    assert!(report.segments_after > 1, "{report:?}");
    assert_eq!(
        report.delta_records,
        whole_chain.delta_records + 1 - report.segments_after as u64,
        "every segment after the first starts whole: {report:?}"
    );
    assert_history(&mut store, &history);
    drop(store);

    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_history(&mut reopened, &history);
    let second = repack_history(&mut reopened, &bases, target).unwrap();
    assert!(second.no_op, "{second:?}");
    assert_eq!(second.delta_records, report.delta_records);
}

#[test]
fn interrupted_delta_repack_recovers_old_or_new_authority() {
    let history = content_map_history(6);
    let bases = history_bases(&history);
    for failpoint in [RepackFailpoint::AfterIntent, RepackFailpoint::AfterHead] {
        let root_parent = tempfile::tempdir().unwrap();
        let root = root_parent.path().join("packed");
        let mut store = metadata_catalog(&root, &history);
        let head_before = fs::read(root.join("catalog.head")).unwrap();
        store.test_set_repack_failpoint(failpoint);
        assert!(repack_history(&mut store, &bases, 1 << 20).is_err());
        drop(store);

        let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
        assert_history(&mut reopened, &history);
        assert!(!root.join("repack.intent").exists());
        assert_eq!(
            fs::read(root.join("catalog.head")).unwrap() == head_before,
            failpoint == RepackFailpoint::AfterIntent
        );
        // Whichever authority survived, finishing the repack converges on
        // the same delta layout.
        let finished = repack_history(&mut reopened, &bases, 1 << 20).unwrap();
        assert_eq!(finished.no_op, failpoint == RepackFailpoint::AfterHead);
        assert_eq!(finished.delta_records, 5);
        assert_history(&mut reopened, &history);
    }
}

/// The `.segment` files in a catalog's segments directory.
fn segment_files(root: &std::path::Path) -> usize {
    fs::read_dir(root.join("segments"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".segment")
        })
        .count()
}

#[test]
fn a_collection_keeps_what_it_is_told_and_retires_the_old_segments() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let mut store = PackedCatalog::create_test(
        &root,
        crate::Durability::Durable,
        DEFAULT_ACTIVE_TARGET_BYTES,
    )
    .unwrap();
    let kept = record(b"kept");
    let dropped = record(b"dropped");
    store.put_records(&[kept, dropped]).unwrap();
    // A second segment holding a record the first holds too: copied once. Beginning
    // a collection seals the active segment.
    drop(store.begin_collection().unwrap());
    store.put_records(&[kept]).unwrap();

    let sources = store.begin_collection().unwrap();
    let before = segment_files(&root);
    let mut copied = std::collections::HashSet::new();
    let mut keep = |listed: &ListedRecord| {
        Ok(if listed.digest == dropped.digest {
            Keep::Drop
        } else if copied.insert(listed.digest) {
            Keep::Copy
        } else {
            Keep::Duplicate
        })
    };
    let built = build_collection(sources, &mut keep, 1 << 20).unwrap();
    assert_eq!(built.counts.content_kept, 1);
    assert_eq!(built.counts.content_dropped, 1);
    assert_eq!(built.counts.segments_written, 1);
    let content = store.content_generation();
    let mut retired = store.publish_collection(built, content).unwrap();
    assert_eq!(retired.segments, before);

    assert_value(&mut store, kept);
    assert!(
        store
            .get(CONTENT_NAMESPACE, dropped.digest)
            .unwrap()
            .is_none()
    );
    // What the collection left out is readable through what it retired, and its
    // files stay until that is dropped.
    let payload = retired
        .get(CONTENT_NAMESPACE, dropped.digest)
        .unwrap()
        .unwrap();
    assert_eq!(payload.bytes(), b"dropped");
    assert_eq!(segment_files(&root), before + 1);
    drop(retired);
    assert_eq!(segment_files(&root), 1);

    store.close().unwrap();
    let mut reopened = PackedCatalog::open(&root, crate::Durability::Durable).unwrap();
    assert_value(&mut reopened, kept);
    assert!(
        reopened
            .get(CONTENT_NAMESPACE, dropped.digest)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_collection_is_refused_when_the_catalog_changed_after_it_began() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let mut store = PackedCatalog::create_test(
        &root,
        crate::Durability::Durable,
        DEFAULT_ACTIVE_TARGET_BYTES,
    )
    .unwrap();
    let first = record(b"first");
    store.put_records(&[first]).unwrap();
    let sources = store.begin_collection().unwrap();
    let late = record(b"written while the collection ran");
    store.put_records(&[late]).unwrap();

    let built = build_collection(sources, &mut |_| Ok(Keep::Copy), 1 << 20).unwrap();
    let content = store.content_generation();
    assert!(matches!(
        store.publish_collection(built, content),
        Err(CatalogError::RepackStaleAuthority)
    ));
    // Nothing was published: both records read, and the replacement was never named.
    assert_value(&mut store, first);
    assert_value(&mut store, late);
    assert_eq!(segment_files(&root), 1);
    let names = fs::read_dir(root.join("segments"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(
        names.iter().all(|name| name.ends_with(".segment")),
        "no temporary file is left: {names:?}"
    );
}

#[test]
fn a_failed_recovery_open_leaves_the_session_marker_for_retry() {
    let root_parent = tempfile::tempdir().unwrap();
    let root = root_parent.path().join("packed");
    let durable = crate::Durability::Durable;
    PackedCatalog::create_test(&root, durable, DEFAULT_ACTIVE_TARGET_BYTES)
        .unwrap()
        .close()
        .unwrap();
    let intent = root.join("repack.intent");
    fs::write(&intent, b"damaged intent").unwrap();
    assert!(PackedCatalog::open(&root, durable).is_err());
    assert!(root.join(SESSION_FILE).is_file());
    fs::remove_file(intent).unwrap();
    PackedCatalog::open(&root, durable)
        .unwrap()
        .close()
        .unwrap();
    assert!(!root.join(SESSION_FILE).exists());
}
