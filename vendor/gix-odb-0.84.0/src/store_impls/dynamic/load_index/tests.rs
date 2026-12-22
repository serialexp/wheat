use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

use gix_object::{Find, Write as _};

fn packed_fixture() -> (
    tempfile::TempDir,
    crate::Handle,
    gix_hash::ObjectId,
    PathBuf,
) {
    let repository = tempfile::tempdir().unwrap();
    let git = || {
        let mut command = Command::new("git");
        command.arg("-C").arg(repository.path());
        command
    };
    let output = git()
        .args(["init", "--bare", "--object-format=sha1"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let objects = repository.path().join("objects");
    let pack_dir = objects.join("pack");
    let odb = crate::at(&objects, gix_hash::Kind::Sha1).unwrap();
    let id = odb
        .write_buf(gix_object::Kind::Blob, b"packed object")
        .unwrap();
    // pack-objects writes only this fixture's temporary pack files.
    let mut child = git()
        .arg("pack-objects")
        .arg(pack_dir.join("pack"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{id}").unwrap();
    let pack = child.wait_with_output().unwrap();
    assert!(
        pack.status.success(),
        "{}",
        String::from_utf8_lossy(&pack.stderr)
    );
    let pack_hash = std::str::from_utf8(&pack.stdout).unwrap().trim();
    let index = pack_dir.join(format!("pack-{pack_hash}.idx"));
    let hex = id.to_string();
    fs::remove_file(objects.join(&hex[..2]).join(&hex[2..])).unwrap();

    let odb = crate::at(&objects, gix_hash::Kind::Sha1).unwrap();
    odb.store_ref().alternate_db_paths().unwrap();
    let metrics = odb.store_ref().metrics();
    assert_eq!(metrics.known_reachable_indices, 1);
    assert_eq!(metrics.open_reachable_indices, 0);
    (repository, odb, id, index)
}

#[test]
fn same_index_path_restored_in_default_refresh_window() {
    let (repository, odb, id, index) = packed_fixture();
    let saved = repository.path().join("saved.idx");
    fs::rename(&index, &saved).unwrap();
    crate::gothab_seam::before_index_rescan(move || fs::rename(saved, index).unwrap());
    assert_eq!(odb.try_find(&id, &mut Vec::new()).unwrap().unwrap().data, b"packed object");
}

#[test]
fn fallible_existence_and_full_prefix_report_index_open_failure() {
    use crate::store::{find::Error, load_index::Error as LoadError, prefix::disambiguate};

    let (repository, odb, id, index) = packed_fixture();
    let saved = repository.path().join("saved.idx");
    fs::rename(&index, &saved).unwrap();
    // A malformed regular file at the known index path forces a permanent
    // open/decode error until we restore it, without relying on permissions.
    fs::write(&index, b"bad index").unwrap();
    let candidate = disambiguate::Candidate::new(id, id.kind().len_in_hex()).unwrap();
    let Err(Error::LoadIndex(LoadError::OpenIndex { path, source })) = odb.try_contains(&id) else {
        panic!("existence check must report the index failure");
    };
    assert_eq!(path, index);
    assert_ne!(source.kind(), std::io::ErrorKind::NotFound);
    assert!(matches!(
        odb.disambiguate_prefix(candidate),
        Err(disambiguate::Error::Contains(Error::LoadIndex(LoadError::OpenIndex { path, .. }))) if path == index
    ));
    fs::remove_file(&index).unwrap();
    fs::rename(&saved, &index).unwrap();
    assert!(odb.try_contains(&id).unwrap());
    assert_eq!(
        odb.disambiguate_prefix(candidate).unwrap(),
        Some(candidate.to_prefix())
    );
    assert_eq!(
        odb.store_ref().metrics().open_reachable_packs,
        0,
        "existence checks don't decode objects"
    );
}

#[test]
fn loose_lookup_reports_io_errors_in_existence_data_header_and_full_prefix() {
    use crate::store::{find::Error, prefix::disambiguate};

    let objects = tempfile::tempdir().unwrap();
    let odb = crate::at(objects.path(), gix_hash::Kind::Sha1).unwrap();
    let loose = crate::loose::Store::at(objects.path(), gix_hash::Kind::Sha1);
    let id = odb
        .write_buf(gix_object::Kind::Blob, b"loose object")
        .unwrap();
    let hex = id.to_string();
    let fanout = objects.path().join(&hex[..2]);
    let path = fanout.join(&hex[2..]);
    assert!(loose.try_contains(&id).unwrap());
    assert!(odb.try_contains(&id).unwrap());
    let saved = objects.path().join("saved");
    fs::rename(&fanout, &saved).unwrap();
    assert!(!loose.try_contains(&id).unwrap());
    assert!(!odb.try_contains(&id).unwrap());
    // An ancestor that isn't a directory yields ENOTDIR, even when run as root.
    fs::write(&fanout, b"file in place of a loose object directory").unwrap();

    let check_loose = |error: crate::loose::find::Error| match error {
        crate::loose::find::Error::Io {
            path: actual,
            source,
            ..
        } => {
            assert_eq!(actual, path);
            assert_eq!(source.kind(), std::io::ErrorKind::NotADirectory);
        }
        other => panic!("expected a loose object I/O error, got {other:?}"),
    };
    let check = |error: Error| match error {
        Error::Loose(error) => check_loose(error),
        Error::LoadPack(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory),
        other => panic!("expected a loose object lookup error, got {other:?}"),
    };
    assert_eq!(loose.try_contains(&id).unwrap_err().kind(), std::io::ErrorKind::NotADirectory);
    check(odb.try_contains(&id).unwrap_err());
    check(
        *odb.try_find(&id, &mut Vec::new())
            .unwrap_err()
            .downcast::<Error>()
            .unwrap(),
    );
    check(
        *crate::Header::try_header(&odb, &id)
            .unwrap_err()
            .downcast::<Error>()
            .unwrap(),
    );
    let candidate = disambiguate::Candidate::new(id, id.kind().len_in_hex()).unwrap();
    let Err(disambiguate::Error::Contains(error)) = odb.disambiguate_prefix(candidate) else {
        panic!("full-length prefix lookup must preserve the loose I/O error");
    };
    check(error);

    fs::remove_file(&fanout).unwrap();
    fs::rename(&saved, &fanout).unwrap();
    assert!(odb.try_contains(&id).unwrap());
    assert_eq!(
        odb.try_find(&id, &mut Vec::new()).unwrap().unwrap().data,
        b"loose object"
    );
}
