//! Forward the bundled file's ABI, retaining its optional capabilities.

use super::{File, panic_status, protect};
use crate::publication_fault;
use rusqlite::ffi::{self, sqlite3_file, sqlite3_int64, sqlite3_io_methods};
use std::{
    ffi::{c_int, c_void},
    ptr,
    sync::Mutex,
};

// Wheat wraps its bundled Unix VFS, whose static tables are full-sized C
// objects even when iVersion exposes only a prefix (e.g. POSIX or scratch).
// Do not use wrap() with third-party VFS implementations.
static TABLES: Mutex<Vec<(usize, &'static sqlite3_io_methods)>> = Mutex::new(Vec::new());

pub(super) fn is_wrapper(methods: *const sqlite3_io_methods) -> bool {
    super::super::unpoison(TABLES.lock())
        .iter()
        .any(|(_, table)| ptr::eq(*table, methods))
}

pub(super) fn wrap(base: &sqlite3_io_methods) -> Option<&'static sqlite3_io_methods> {
    if !(1..=3).contains(&base.iVersion)
        || base.xClose.is_none()
        || base.xRead.is_none()
        || base.xWrite.is_none()
        || base.xTruncate.is_none()
        || base.xSync.is_none()
        || base.xFileSize.is_none()
        || base.xLock.is_none()
        || base.xUnlock.is_none()
        || base.xCheckReservedLock.is_none()
        || base.xFileControl.is_none()
        || base.xSectorSize.is_none()
        || base.xDeviceCharacteristics.is_none()
    {
        return None;
    }
    let key = ptr::from_ref(base).addr();
    let mut tables = super::super::unpoison(TABLES.lock());
    if let Some(&(_, table)) = tables.iter().find(|&&(candidate, _)| candidate == key) {
        return Some(table);
    }
    let table = Box::leak(Box::new(sqlite3_io_methods {
        iVersion: base.iVersion,
        xClose: Some(close),
        xRead: base.xRead.map(|_| read as _),
        xWrite: base.xWrite.map(|_| write as _),
        xTruncate: base.xTruncate.map(|_| truncate as _),
        xSync: base.xSync.map(|_| sync as _),
        xFileSize: base.xFileSize.map(|_| file_size as _),
        xLock: base.xLock.map(|_| lock as _),
        xUnlock: base.xUnlock.map(|_| unlock as _),
        xCheckReservedLock: base.xCheckReservedLock.map(|_| check_reserved_lock as _),
        xFileControl: base.xFileControl.map(|_| file_control as _),
        xSectorSize: base.xSectorSize.map(|_| sector_size as _),
        xDeviceCharacteristics: base
            .xDeviceCharacteristics
            .map(|_| device_characteristics as _),
        xShmMap: base
            .xShmMap
            .filter(|_| base.iVersion >= 2)
            .map(|_| shm_map as _),
        xShmLock: base
            .xShmLock
            .filter(|_| base.iVersion >= 2)
            .map(|_| shm_lock as _),
        xShmBarrier: base
            .xShmBarrier
            .filter(|_| base.iVersion >= 2)
            .map(|_| shm_barrier as _),
        xShmUnmap: base
            .xShmUnmap
            .filter(|_| base.iVersion >= 2)
            .map(|_| shm_unmap as _),
        xFetch: base
            .xFetch
            .filter(|_| base.iVersion >= 3)
            .map(|_| fetch as _),
        xUnfetch: base
            .xUnfetch
            .filter(|_| base.iVersion >= 3)
            .map(|_| unfetch as _),
    }));
    tables.push((key, table));
    Some(table)
}

macro_rules! delegate {
    ($base:expr, $method:ident $(, $arg:expr)*) => {{
        let base = $base;
        ((*(*base).pMethods).$method.unwrap_unchecked())(base $(, $arg)*)
    }};
}

macro_rules! forward {
    ($name:ident, $method:ident, ($($arg:ident: $ty:ty),*) $(-> $ret:ty)?) => {
        unsafe extern "C" fn $name(file: *mut sqlite3_file, $($arg: $ty),*) $(-> $ret)? {
            // SAFETY: live wrapper, original method available for this version.
            unsafe { delegate!((*file.cast::<File>()).base.as_ptr(), $method $(, $arg)*) }
        }
    };
}

// Hard I/O errors can be swallowed by an implicit checkpoint. A probe's
// zero-filled SHORT_READ and transient BUSY are not database poison.
fn checkpoint_error(file: &File, rc: c_int) -> c_int {
    if rc != ffi::SQLITE_IOERR_SHORT_READ
        && matches!(rc & 0xff, ffi::SQLITE_IOERR | ffi::SQLITE_FULL)
        && let Some(authority) = file.authority.as_ref()
    {
        authority.db.latch(rc);
    }
    rc
}

macro_rules! checkpoint_call {
    ($name:ident, $method:ident, ($($arg:ident: $ty:ty),*)) => {
        unsafe extern "C" fn $name(file: *mut sqlite3_file, $($arg: $ty),*) -> c_int {
            let file = unsafe { &*file.cast::<File>() };
            let rc = unsafe { delegate!(file.base.as_ptr(), $method $(, $arg)*) };
            checkpoint_error(file, rc)
        }
    };
}

checkpoint_call!(read, xRead, (out: *mut c_void, len: c_int, offset: sqlite3_int64));
// A compound SQLite operation must not write more evidence after a
// concurrent/suppressed failure, even before it returns to the checked API.
unsafe extern "C" fn write(
    file: *mut sqlite3_file,
    input: *const c_void,
    len: c_int,
    offset: sqlite3_int64,
) -> c_int {
    let header = unsafe { &*file.cast::<File>() };
    let Some(authority) = header.authority.as_ref() else {
        return unsafe { delegate!(header.base.as_ptr(), xWrite, input, len, offset) };
    };
    let db = authority.db.as_ref();
    protect(
        || panic_status(Some(db)),
        || db.checked_io(|| unsafe { delegate!(header.base.as_ptr(), xWrite, input, len, offset) }),
    )
}
unsafe extern "C" fn file_size(file: *mut sqlite3_file, out: *mut sqlite3_int64) -> c_int {
    let file = unsafe { &*file.cast::<File>() };
    #[cfg(test)]
    if file
        .authority
        .as_ref()
        .is_some_and(|a| a.kind == super::Kind::Database)
        && super::super::tests::checkpoint_size_fault()
    {
        return checkpoint_error(file, ffi::SQLITE_IOERR_FSTAT);
    }
    let rc = unsafe { delegate!(file.base.as_ptr(), xFileSize, out) };
    checkpoint_error(file, rc)
}
checkpoint_call!(lock, xLock, (level: c_int));
forward!(unlock, xUnlock, (level: c_int) -> c_int);
forward!(check_reserved_lock, xCheckReservedLock, (out: *mut c_int) -> c_int);
unsafe extern "C" fn file_control(file: *mut sqlite3_file, op: c_int, arg: *mut c_void) -> c_int {
    let file = unsafe { &*file.cast::<File>() };
    if op == ffi::SQLITE_FCNTL_SIZE_HINT
        && let Some(authority) = &file.authority
    {
        return authority.db.checked_io(|| {
            let rc = unsafe { delegate!(file.base.as_ptr(), xFileControl, op, arg) };
            if rc == ffi::SQLITE_NOTFOUND {
                ffi::SQLITE_OK
            } else {
                rc
            }
        });
    }
    unsafe { delegate!(file.base.as_ptr(), xFileControl, op, arg) }
}
forward!(sector_size, xSectorSize, () -> c_int);
forward!(device_characteristics, xDeviceCharacteristics, () -> c_int);
checkpoint_call!(shm_lock, xShmLock, (offset: c_int, count: c_int, flags: c_int));
forward!(shm_barrier, xShmBarrier, ());
forward!(fetch, xFetch, (offset: sqlite3_int64, len: c_int, out: *mut *mut c_void) -> c_int);
forward!(unfetch, xUnfetch, (offset: sqlite3_int64, value: *mut c_void) -> c_int);

unsafe extern "C" fn close(file: *mut sqlite3_file) -> c_int {
    // SAFETY: SQLite invokes xClose exactly once per initialized wrapper.
    // Consume the Rust fields, retaining authority through delegated close.
    let mut header = unsafe { file.cast::<File>().read() };
    unsafe { (*file).pMethods = ptr::null() };
    let authority = header.authority.take();
    let db = authority.as_ref().map(|auth| auth.db.as_ref());
    protect(
        || panic_status(db),
        || {
            let rc = unsafe { delegate!(header.base.as_ptr(), xClose) };
            db.map_or(rc, |db| db.latch(rc))
        },
    )
}

unsafe extern "C" fn sync(file: *mut sqlite3_file, flags: c_int) -> c_int {
    // SAFETY: SQLite owns live file storage and serializes operations on it.
    let header = unsafe { &mut *file.cast::<File>() };
    let Some(authority) = header.authority.as_mut() else {
        return unsafe { delegate!(header.base.as_ptr(), xSync, flags) };
    };
    let db = authority.db.as_ref();
    protect(
        || panic_status(Some(db)),
        || {
            db.checked_io(|| {
                if !matches!(db.leaf_inode(authority.kind, true), Ok(Some(inode)) if inode == authority.inode) {
                    return ffi::SQLITE_IOERR_FSYNC;
                }
                let [base_site, directory_site, device_site] = authority.kind.sync_sites();
                if publication_fault::before(base_site).is_err() {
                    return ffi::SQLITE_IOERR_FSYNC;
                }
                let ordinary = ffi::SQLITE_SYNC_NORMAL | (flags & ffi::SQLITE_SYNC_DATAONLY);
                let rc = unsafe { delegate!(header.base.as_ptr(), xSync, ordinary) };
                tracing::trace!(
                    site = base_site,
                    device = db.device,
                    flags,
                    delegated_flags = ordinary,
                    code = rc,
                    "strict SQLite file sync"
                );
                if rc != ffi::SQLITE_OK {
                    return rc;
                }
                let rc = db.barrier(authority.first_sync, directory_site, device_site);
                if rc == ffi::SQLITE_OK {
                    authority.first_sync = false;
                }
                rc
            })
        },
    )
}

unsafe extern "C" fn truncate(file: *mut sqlite3_file, size: sqlite3_int64) -> c_int {
    let header = unsafe { &*file.cast::<File>() };
    let Some(authority) = header.authority.as_ref() else {
        return unsafe { delegate!(header.base.as_ptr(), xTruncate, size) };
    };
    let db = authority.db.as_ref();
    protect(
        || panic_status(Some(db)),
        || db.checked_io(|| unsafe { delegate!(header.base.as_ptr(), xTruncate, size) }),
    )
}

unsafe extern "C" fn shm_map(
    file: *mut sqlite3_file,
    page: c_int,
    page_size: c_int,
    extend: c_int,
    out: *mut *mut c_void,
) -> c_int {
    let header = unsafe { &*file.cast::<File>() };
    let Some(authority) = header.authority.as_ref() else {
        return unsafe { delegate!(header.base.as_ptr(), xShmMap, page, page_size, extend, out) };
    };
    let db = authority.db.as_ref();
    protect(
        || panic_status(Some(db)),
        || {
            if page == 0
                && db
                    .verify_parent()
                    .and_then(|()| db.verify_leaf(super::Kind::Shm, false))
                    .is_err()
            {
                return db.latch(ffi::SQLITE_IOERR_SHMOPEN);
            }
            let rc =
                unsafe { delegate!(header.base.as_ptr(), xShmMap, page, page_size, extend, out) };
            checkpoint_error(header, rc)
        },
    )
}

unsafe extern "C" fn shm_unmap(file: *mut sqlite3_file, delete: c_int) -> c_int {
    let header = unsafe { &*file.cast::<File>() };
    let Some(authority) = header.authority.as_ref() else {
        return unsafe { delegate!(header.base.as_ptr(), xShmUnmap, delete) };
    };
    let db = authority.db.as_ref();
    protect(
        || panic_status(Some(db)),
        || {
            if delete == 0 {
                return unsafe { delegate!(header.base.as_ptr(), xShmUnmap, 0) };
            }
            // SHM is derived. On poison don't delete it, but release mappings
            // and locks. The subsequent WAL xDelete barriers a successful close.
            let mut called = false;
            let rc = db.checked_io(|| {
                if db
                    .verify_parent()
                    .and_then(|()| db.verify_leaf(super::Kind::Shm, false))
                    .is_err()
                {
                    return ffi::SQLITE_IOERR_SHMOPEN;
                }
                called = true;
                unsafe { delegate!(header.base.as_ptr(), xShmUnmap, delete) }
            });
            if !called {
                let cleanup = unsafe { delegate!(header.base.as_ptr(), xShmUnmap, 0) };
                if cleanup != ffi::SQLITE_OK {
                    return cleanup;
                }
            }
            rc
        },
    )
}
