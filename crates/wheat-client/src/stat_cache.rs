//! A workspace's stat cache: for each tracked path, the stat its leaf had when status
//! last read it and what the read found, so status reads only the files whose stat
//! changed. It lives in `.wheat/stat.sqlite`; it is a cache, emptied when unreadable.
//!
//! An entry is kept only when its leaf's mtime is older than a timestamp the
//! filesystem gave at the start of the read (Git's "racily clean" problem): a write
//! after the leaf's stat was taken then gets a later mtime, so it changes the stat
//! even when it keeps the length. A leaf written in the same instant as the read is
//! read again next time.
//!
//! A read loads every entry in one scan: status looks up each tracked path, and one
//! query per path costs more than the scan.

use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::{self, Write as _},
    path::Path,
};

use anyhow::{Context, Result};
use rusqlite::{Connection, ErrorCode, OpenFlags, Row, ffi, params};
use wheat_core::{ContentId, FileKind};

use crate::{
    sys,
    workspace_files::{FileSamples, FileStamp},
};

const SCHEMA_VERSION: i64 = 1;
const SCHEMA: &str = include_str!("stat_cache_sql/schema.sql");
const DROP: &str = include_str!("stat_cache_sql/drop.sql");
const ALL: &str = include_str!("stat_cache_sql/all.sql");
const PUT: &str = include_str!("stat_cache_sql/put.sql");
const DELETE: &str = include_str!("stat_cache_sql/delete.sql");

/// The cache's file in a workspace's control directory.
pub(crate) const STAT_CACHE_FILE: &str = "stat.sqlite";
/// The file whose mtime gives the filesystem's time at the start of a read.
const CLOCK_FILE: &str = "stat.clock";
const DB_FILES: [&str; 4] = [
    STAT_CACHE_FILE,
    "stat.sqlite-wal",
    "stat.sqlite-shm",
    "stat.sqlite-journal",
];
pub(crate) fn cache_entries() -> impl Iterator<Item = &'static str> {
    [CLOCK_FILE].into_iter().chain(DB_FILES)
}

pub(crate) fn is_cache_entry(name: &str) -> bool {
    cache_entries().any(|entry| entry == name)
}

const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What status found in a leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Observed {
    pub(crate) kind: FileKind,
    /// The canonical content's ID.
    pub(crate) content: ContentId,
    /// The canonical content's length.
    pub(crate) bytes: usize,
    pub(crate) text: bool,
    pub(crate) samples: Option<FileSamples>,
}

/// A workspace's stat cache, open for one read of the workspace. Entries recorded are
/// written by [`StatCache::finish`].
pub(crate) struct StatCache {
    connection: Connection,
    control: File,
    parent: std::path::PathBuf,
    /// The filesystem's time when the read started, in nanoseconds.
    clock_ns: i64,
    entries: HashMap<String, (FileStamp, Observed)>,
    pending: Vec<(String, FileStamp, Observed)>,
}

impl StatCache {
    /// Open from the control directory held by the workspace operation.
    #[tracing::instrument(name = "stat_cache_open", level = "debug", skip_all)]
    pub(crate) fn open_in(control: &File) -> Result<Self> {
        let parent = sys::verified_path::verified_directory(control)?;
        let opened = connect(control, &parent).and_then(|connection| {
            let entries = load(&connection)?;
            Ok((connection, entries))
        });
        let (connection, entries) = match opened {
            Ok(opened) => opened,
            Err(error) if corrupt(&error) => {
                sys::verified_path::verify_directory(control, &parent)?;
                for name in DB_FILES {
                    match sys::remove_file_at(control, name) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error).context("cannot reset the stat cache"),
                    }
                }
                let connection = connect(control, &parent).context("cannot open the stat cache")?;
                (connection, HashMap::new())
            }
            Err(error) => return Err(error).context("cannot open the stat cache"),
        };
        Ok(Self {
            connection,
            control: control.try_clone()?,
            parent,
            clock_ns: filesystem_clock(control).unwrap_or(i64::MIN),
            entries,
            pending: Vec::new(),
        })
    }

    /// The stamp `path` had when it was recorded and what it held then.
    pub(crate) fn get(&self, path: &str) -> Option<&(FileStamp, Observed)> {
        self.entries.get(path)
    }

    /// Records that a leaf with `stamp` at `path` holds `observed`, unless its mtime
    /// is not older than the read's start.
    pub(crate) fn record(&mut self, path: &str, stamp: FileStamp, observed: Observed) {
        if stamp.mtime_ns < self.clock_ns {
            self.pending.push((path.to_owned(), stamp, observed));
        }
    }

    /// Writes the entries recorded. With `tracked`, every tracked path, entries for
    /// other paths are dropped once they outnumber the tracked ones.
    #[tracing::instrument(name = "stat_cache_finish", level = "debug", skip_all)]
    pub(crate) fn finish(mut self, tracked: Option<&BTreeSet<String>>) -> Result<()> {
        if self.pending.is_empty()
            && tracked.is_none_or(|tracked| self.entries.len() <= 2 * tracked.len() + 1024)
        {
            return Ok(());
        }
        sys::verified_path::verify_directory(&self.control, &self.parent)?;
        let transaction = self.connection.transaction()?;
        {
            let mut put = transaction.prepare_cached(PUT)?;
            for (path, stamp, observed) in &self.pending {
                put.execute(params![
                    path,
                    stamp.size as i64,
                    stamp.mtime_ns,
                    stamp.ctime_ns,
                    stamp.inode as i64,
                    stamp.device as i64,
                    stamp.mode,
                    kind_code(observed.kind),
                    observed.content.as_bytes(),
                    observed.bytes as i64,
                    observed.text,
                    observed.samples.as_ref().map(|samples| samples.as_slice()),
                ])?;
            }
            if let Some(tracked) = tracked
                && self.entries.len() > 2 * tracked.len() + 1024
            {
                let mut delete = transaction.prepare(DELETE)?;
                for path in self.entries.keys() {
                    if !tracked.contains(path) {
                        delete.execute([path])?;
                    }
                }
            }
        }
        transaction.commit()?;
        Ok(())
    }
}

/// Every entry in the cache. A row this version cannot read is left out, as good as
/// no row.
fn load(connection: &Connection) -> rusqlite::Result<HashMap<String, (FileStamp, Observed)>> {
    let mut statement = connection.prepare(ALL)?;
    let mut rows = statement.query([])?;
    let mut entries = HashMap::new();
    while let Some(row) = rows.next()? {
        if let Some(entry) = entry(row)? {
            entries.insert(row.get(0)?, entry);
        }
    }
    Ok(entries)
}

fn entry(row: &Row<'_>) -> rusqlite::Result<Option<(FileStamp, Observed)>> {
    let stamp = FileStamp {
        size: row.get::<_, i64>(1)? as u64,
        mtime_ns: row.get(2)?,
        ctime_ns: row.get(3)?,
        inode: row.get::<_, i64>(4)? as u64,
        device: row.get::<_, i64>(5)? as u64,
        mode: row.get(6)?,
    };
    let samples = match row.get_ref(11)?.as_blob_or_null()? {
        None => Ok(None),
        Some(samples) => <[u8; 32]>::try_from(samples).map(Some),
    };
    let (Some(kind), Ok(content), Ok(bytes), Ok(samples)) = (
        kind_of(row.get(7)?),
        <[u8; 32]>::try_from(row.get_ref(8)?.as_blob()?),
        usize::try_from(row.get::<_, i64>(9)?),
        samples,
    ) else {
        return Ok(None);
    };
    Ok(Some((
        stamp,
        Observed {
            kind,
            content: ContentId::from_digest(content),
            bytes,
            text: row.get(10)?,
            samples,
        },
    )))
}

fn corrupt(error: &anyhow::Error) -> bool {
    matches!(
        error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code),
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
    )
}

fn connect(control: &File, parent: &Path) -> Result<Connection> {
    // The stock SQLite VFS needs a pathname for the main database and sidecars.
    // Open/check the main entry through the held directory first. Check existing
    // sidecars through that same directory. The private control namespace must
    // remain under cooperative control while SQLite uses it: these checks do
    // not promise protection against concurrent ABA substitution by non-Wheat
    // writers during VFS calls.
    let expected = sys::open_file_at(control, STAT_CACHE_FILE, sys::OpenFile::LOCK)?;
    anyhow::ensure!(
        sys::verified_path::single_link(&expected)?,
        "invalid stat cache file"
    );
    for name in &DB_FILES[1..] {
        match sys::open_file_at(control, name, sys::OpenFile::READ) {
            Ok(file) => anyhow::ensure!(
                sys::verified_path::single_link(&file)?,
                "invalid stat cache sidecar {name}"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                return Err(error).with_context(|| format!("open stat cache sidecar {name}"));
            }
        }
    }
    sys::verified_path::verify_directory(control, parent)?;
    let connection = Connection::open_with_flags(
        parent.join(STAT_CACHE_FILE),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    sys::verified_path::verify_directory(control, parent)?;
    let current = sys::open_file_at(control, STAT_CACHE_FILE, sys::OpenFile::READ)?;
    anyhow::ensure!(
        sys::same_file(&expected.metadata()?, &current.metadata()?),
        "stat cache file changed during open"
    );
    let mut moved: std::ffi::c_int = 1;
    // SAFETY: the connection is held and used on this thread; HAS_MOVED takes
    // a pointer to a writable int and does not retain it.
    let rc = unsafe {
        ffi::sqlite3_file_control(
            connection.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_HAS_MOVED,
            std::ptr::from_mut(&mut moved).cast(),
        )
    };
    anyhow::ensure!(
        rc == ffi::SQLITE_OK && moved == 0,
        "SQLite opened a displaced stat cache file"
    );
    // Close our main-file descriptors before executing SQL: POSIX close can
    // release process-wide advisory locks on the inode.
    drop(current);
    drop(expected);
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        connection.execute_batch(DROP)?;
        connection.execute_batch(SCHEMA)?;
        connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    Ok(connection)
}

/// File mtimes and the cache clock come from the same filesystem. If the clock
/// cannot be written safely, callers don't record results from this scan.
fn filesystem_clock(control: &File) -> Result<i64> {
    let mut file = sys::open_file_at(control, CLOCK_FILE, sys::OpenFile::LOCK)?;
    anyhow::ensure!(
        sys::verified_path::single_link(&file)?,
        "invalid stat cache clock"
    );
    file.write_all(b"stat cache clock\n")?;
    Ok(mtime_ns(&file.metadata()?))
}

#[cfg(unix)]
fn mtime_ns(metadata: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt as _;
    metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec()
}

/// Workspace files are only read on Unix; elsewhere nothing is recorded.
#[cfg(not(unix))]
fn mtime_ns(_metadata: &std::fs::Metadata) -> i64 {
    i64::MIN
}

fn kind_code(kind: FileKind) -> i64 {
    match kind {
        FileKind::Regular => 0,
        FileKind::Executable => 1,
        FileKind::Symlink => 2,
        FileKind::GitSubmodule => 3,
    }
}

fn kind_of(code: i64) -> Option<FileKind> {
    match code {
        0 => Some(FileKind::Regular),
        1 => Some(FileKind::Executable),
        2 => Some(FileKind::Symlink),
        3 => Some(FileKind::GitSubmodule),
        _ => None,
    }
}
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn cache_remains_with_the_opened_control_directory() {
        let temp = tempfile::tempdir().unwrap();
        let control = temp.path().join(".wheat");
        let moved = temp.path().join("original");
        fs::create_dir(&control).unwrap();
        let opened = sys::open_directory(&control).unwrap();
        fs::rename(&control, &moved).unwrap();
        fs::create_dir(&control).unwrap();
        StatCache::open_in(&opened).unwrap().finish(None).unwrap();
        assert!(moved.join(STAT_CACHE_FILE).is_file());
        assert!(fs::read_dir(control).unwrap().next().is_none());
    }

    #[test]
    fn redirected_database_and_sidecars_are_not_opened_or_reset() {
        let temp = tempfile::tempdir().unwrap();
        let control = temp.path().join(".wheat");
        fs::create_dir(&control).unwrap();
        let opened = sys::open_directory(&control).unwrap();
        let outside = temp.path().join("outside");
        fs::write(&outside, b"keep me").unwrap();
        for name in DB_FILES {
            let link = control.join(name);
            symlink(&outside, &link).unwrap();
            assert!(StatCache::open_in(&opened).is_err(), "accepted {name}");
            assert_eq!(fs::read(&outside).unwrap(), b"keep me");
            assert!(link.is_symlink(), "removed redirected {name}");
            fs::remove_file(link).unwrap();
        }
    }
}
