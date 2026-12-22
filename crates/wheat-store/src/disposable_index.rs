//! SQLite boundary shared by the rebuildable frontier, history and conflict indexes.

use std::{io, path::Path, time::Duration};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::OsString;

use rusqlite::{Connection, ErrorCode};

use crate::directory_fs::PrivateDirectory;

pub(crate) fn open<E: From<io::Error> + From<rusqlite::Error>>(
    path: &Path,
    busy_timeout: Duration,
    initialize: impl Fn(&Connection) -> rusqlite::Result<()>,
) -> Result<Connection, E> {
    let name = path
        .file_name()
        .ok_or(io::ErrorKind::InvalidInput)
        .map_err(io::Error::from)?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = PrivateDirectory::open(parent, false)?;
    let names = ["", "-journal", "-wal", "-shm"].map(|suffix| {
        let mut entry = name.to_os_string();
        entry.push(suffix);
        entry
    });

    let connect = || -> Result<Result<Connection, rusqlite::Error>, io::Error> {
        // Stock SQLite needs a pathname for the lifetime of the connection,
        // including later sidecar access. The private namespace must remain
        // under cooperative control; path verification does not prevent ABA.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let (parent, flags) = {
            use rusqlite::OpenFlags;
            let parent = PrivateDirectory::dependency_path(parent);
            verify_entries(&directory, &parent, &names)?;
            (
                parent,
                OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let flags = rusqlite::OpenFlags::default();
        let connection = Connection::open_with_flags(parent.join(name), flags);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let exists = verify_entries(&directory, &parent, &names)?;
            if connection.is_ok() && !exists {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "cache database vanished during open",
                ));
            }
        }
        Ok(connection.and_then(|connection| {
            connection.busy_timeout(busy_timeout)?;
            connection.pragma_update(None, "journal_mode", "WAL")?;
            connection.pragma_update(None, "synchronous", "NORMAL")?;
            initialize(&connection)?;
            Ok(connection)
        }))
    };

    match connect()? {
        Err(error)
            if matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
            ) =>
        {
            // Operational failures (busy, permission, open errors) do not
            // authorize deleting a database. Validate all entries again before
            // recovery, without opening regular-file descriptors that could
            // release an existing SQLite connection's POSIX locks on close.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            verify_entries(&directory, parent, &names)?;
            for entry in &names {
                match directory.unlink(entry) {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(connect()??)
        }
        result => Ok(result?),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn verify_entries(
    directory: &PrivateDirectory,
    parent: &Path,
    names: &[OsString; 4],
) -> io::Result<bool> {
    directory.verify_path(parent)?;
    let exists = directory.has_private_file(&names[0])?;
    for name in &names[1..] {
        directory.has_private_file(name)?;
    }
    Ok(exists)
}
