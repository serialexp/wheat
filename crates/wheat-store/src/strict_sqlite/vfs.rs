//! Public SQLite VFS ABI adapter. The Unix implementation owns all locking,
//! mapping and file descriptors. Each wrapper has aligned, opaque trailing
//! storage for the Unix file object; only the Unix methods interpret it.

mod methods;

use std::{
    ffi::{CStr, c_char, c_double, c_int, c_void},
    mem::{align_of, size_of},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::{self, NonNull},
    sync::{Arc, OnceLock},
};

use rusqlite::ffi::{self, sqlite3_file, sqlite3_vfs};

use super::{Database, Kind, OPENING, VFS_NAME};
use crate::publication_fault;

const ALIGNMENT: usize = align_of::<libc::max_align_t>();
const HEADER: usize = size_of::<File>();
const _: () = assert!(align_of::<File>() <= 8);

#[repr(C)]
struct File {
    public: sqlite3_file,
    base: NonNull<sqlite3_file>,
    authority: Option<Authority>,
}

struct Authority {
    db: Arc<Database>,
    kind: Kind,
    inode: u64,
    // First sync of each open also adopts a preexisting visible namespace
    // after an ambiguous crash. This is cheap relative to the device flush.
    first_sync: bool,
}

pub(super) fn protect(on_panic: impl FnOnce() -> c_int, op: impl FnOnce() -> c_int) -> c_int {
    match catch_unwind(AssertUnwindSafe(op)) {
        Ok(rc) => rc,
        Err(payload) => {
            // Dropping an arbitrary panic payload could panic again in C.
            std::mem::forget(payload);
            on_panic()
        }
    }
}

fn panic_status(db: Option<&Database>) -> c_int {
    db.map_or(ffi::SQLITE_IOERR, |db| db.latch(ffi::SQLITE_IOERR))
}

pub(super) fn register() -> c_int {
    static INIT: OnceLock<c_int> = OnceLock::new();
    *INIT.get_or_init(|| {
        // SAFETY: the bundled Unix VFS has static lifetime and a full-sized
        // C method table even when iVersion exposes only a prefix. SQLite
        // retains the successful registration; we never unregister it.
        unsafe {
            let base = ffi::sqlite3_vfs_find(c"unix".as_ptr());
            let Some(base) = base.as_ref() else {
                return ffi::SQLITE_NOTFOUND;
            };
            if !(1..=3).contains(&base.iVersion) || base.szOsFile <= 0 {
                return ffi::SQLITE_MISUSE;
            }
            let Some(bytes) = base.szOsFile.checked_add((HEADER + ALIGNMENT - 1) as c_int) else {
                return ffi::SQLITE_TOOBIG;
            };
            if base.xOpen.is_none()
                || base.xDelete.is_none()
                || base.xAccess.is_none()
                || base.xFullPathname.is_none()
            {
                return ffi::SQLITE_MISUSE;
            }
            let wrapped = Box::new(sqlite3_vfs {
                iVersion: base.iVersion,
                szOsFile: bytes,
                mxPathname: base.mxPathname,
                pNext: ptr::null_mut(),
                zName: VFS_NAME.as_ptr(),
                pAppData: ptr::from_ref(base).cast_mut().cast(),
                xOpen: Some(open),
                xDelete: Some(delete),
                xAccess: base.xAccess.map(|_| access as _),
                xFullPathname: base.xFullPathname.map(|_| full_pathname as _),
                xDlOpen: base.xDlOpen.map(|_| dl_open as _),
                xDlError: base.xDlError.map(|_| dl_error as _),
                xDlSym: base.xDlSym.map(|_| dl_sym as _),
                xDlClose: base.xDlClose.map(|_| dl_close as _),
                xRandomness: base.xRandomness.map(|_| randomness as _),
                xSleep: base.xSleep.map(|_| sleep as _),
                xCurrentTime: base.xCurrentTime.map(|_| current_time as _),
                xGetLastError: base.xGetLastError.map(|_| last_error as _),
                xCurrentTimeInt64: base.xCurrentTimeInt64.map(|_| current_time64 as _),
                xSetSystemCall: base.xSetSystemCall.map(|_| set_syscall as _),
                xGetSystemCall: base.xGetSystemCall.map(|_| get_syscall as _),
                xNextSystemCall: base.xNextSystemCall.map(|_| next_syscall as _),
            });
            let wrapped = Box::into_raw(wrapped);
            let rc = ffi::sqlite3_vfs_register(wrapped, 0);
            if rc != ffi::SQLITE_OK {
                drop(Box::from_raw(wrapped));
            }
            rc
        }
    })
}

// SQLite passes the registered wrapper in each callback. Pass the *original*
// VFS pointer to its own method: pAppData is private to that implementation.
unsafe fn base(wrapped: *mut sqlite3_vfs) -> *mut sqlite3_vfs {
    unsafe { (*wrapped).pAppData.cast() }
}

macro_rules! forward {
    ($name:ident, $method:ident, ($($arg:ident: $ty:ty),*) $(-> $ret:ty)?) => {
        unsafe extern "C" fn $name(wrapped: *mut sqlite3_vfs, $($arg: $ty),*) $(-> $ret)? {
            // SAFETY: installed only if the original method exists; SQLite
            // supplied these arguments to that VFS ABI unchanged.
            unsafe {
                let base = base(wrapped);
                ((*base).$method.unwrap_unchecked())(base, $($arg),*)
            }
        }
    };
}

type DlSymbol = Option<unsafe extern "C" fn(*mut sqlite3_vfs, *mut c_void, *const c_char)>;
forward!(access, xAccess, (name: *const c_char, flags: c_int, out: *mut c_int) -> c_int);
forward!(full_pathname, xFullPathname, (name: *const c_char, len: c_int, out: *mut c_char) -> c_int);
forward!(dl_open, xDlOpen, (name: *const c_char) -> *mut c_void);
forward!(dl_error, xDlError, (len: c_int, out: *mut c_char));
forward!(dl_sym, xDlSym, (handle: *mut c_void, name: *const c_char) -> DlSymbol);
forward!(dl_close, xDlClose, (handle: *mut c_void));
forward!(randomness, xRandomness, (len: c_int, out: *mut c_char) -> c_int);
forward!(sleep, xSleep, (micros: c_int) -> c_int);
forward!(current_time, xCurrentTime, (out: *mut c_double) -> c_int);
forward!(last_error, xGetLastError, (len: c_int, out: *mut c_char) -> c_int);
forward!(current_time64, xCurrentTimeInt64, (out: *mut ffi::sqlite3_int64) -> c_int);
forward!(set_syscall, xSetSystemCall, (name: *const c_char, call: ffi::sqlite3_syscall_ptr) -> c_int);
forward!(get_syscall, xGetSystemCall, (name: *const c_char) -> ffi::sqlite3_syscall_ptr);
forward!(next_syscall, xNextSystemCall, (name: *const c_char) -> *const c_char);

unsafe extern "C" fn open(
    wrapped: *mut sqlite3_vfs,
    name: ffi::sqlite3_filename,
    out: *mut sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    // SAFETY: SQLite allocates szOsFile live bytes; pMethods must be null
    // whenever it is not responsible for closing an initialized wrapper.
    unsafe { (*out).pMethods = ptr::null() };
    let mut db = None;
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: callback pointers and every non-null name come from SQLite.
        unsafe { open_impl(wrapped, name, out, flags, out_flags, &mut db) }
    }));
    match result {
        Ok(rc) => rc,
        Err(payload) => {
            std::mem::forget(payload);
            panic_status(db.as_deref())
        }
    }
}

unsafe fn open_impl(
    wrapped: *mut sqlite3_vfs,
    name: ffi::sqlite3_filename,
    out: *mut sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
    db: &mut Option<Arc<Database>>,
) -> c_int {
    let kind = if flags & ffi::SQLITE_OPEN_MAIN_DB != 0 {
        if name.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }
        let Some((owner, Kind::Database)) = Database::lookup(unsafe { CStr::from_ptr(name) })
        else {
            return ffi::SQLITE_CANTOPEN;
        };
        if OPENING.get() != Arc::as_ptr(&owner) || flags & ffi::SQLITE_OPEN_READWRITE == 0 {
            return ffi::SQLITE_CANTOPEN;
        }
        *db = Some(owner);
        Some(Kind::Database)
    } else if flags & (ffi::SQLITE_OPEN_WAL | ffi::SQLITE_OPEN_MAIN_JOURNAL) != 0 {
        let kind = if flags & ffi::SQLITE_OPEN_WAL != 0 {
            Kind::Wal
        } else {
            Kind::Journal
        };
        if name.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }
        // SAFETY: the original (never copied or synthesized) xOpen argument
        // has exactly the WAL or main journal flag required by this C API.
        let main = unsafe { ffi::sqlite3_database_file_object(name) };
        if main.is_null() || !methods::is_wrapper(unsafe { (*main).pMethods }) {
            return ffi::SQLITE_CANTOPEN;
        }
        let authority = unsafe { &(*main.cast::<File>()).authority };
        let Some(authority) = authority.as_ref().filter(|a| a.kind == Kind::Database) else {
            return ffi::SQLITE_CANTOPEN;
        };
        *db = Some(Arc::clone(&authority.db));
        if unsafe { CStr::from_ptr(name) } != authority.db.name(kind) {
            return authority.db.latch(ffi::SQLITE_CANTOPEN);
        }
        Some(kind)
    } else if !name.is_null() || flags & ffi::SQLITE_OPEN_DELETEONCLOSE == 0 {
        // Only SQLite's anonymous scratch files are allowed outside the
        // enrolled names; in particular we don't support super-journals.
        return ffi::SQLITE_CANTOPEN;
    } else {
        None
    };

    if let (Some(db), Some(kind)) = (db.as_ref(), kind) {
        return db.checked_io(|| unsafe {
            open_base(wrapped, name, out, flags, out_flags, Some((db, kind)))
        });
    }
    unsafe { open_base(wrapped, name, out, flags, out_flags, None) }
}

unsafe fn open_base(
    wrapped: *mut sqlite3_vfs,
    name: ffi::sqlite3_filename,
    out: *mut sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
    db: Option<(&Arc<Database>, Kind)>,
) -> c_int {
    let mut before = None;
    if let Some((db, kind)) = db {
        let rc = db.status();
        if rc != ffi::SQLITE_OK {
            return rc;
        }
        match db.verify_parent().and_then(|()| db.leaf_inode(kind, false)) {
            Ok(inode) => before = inode,
            Err(_) => return ffi::SQLITE_CANTOPEN,
        }
        if kind == Kind::Database {
            if before.is_none() && flags & ffi::SQLITE_OPEN_CREATE == 0 {
                // Admission checked definite absence before taking the gate.
                // Losing the main at handoff is not that ordinary miss.
                return ffi::SQLITE_CANTOPEN;
            }
            if Kind::ALL
                .into_iter()
                .skip(1)
                .any(|kind| db.verify_leaf(kind, false).is_err())
            {
                return ffi::SQLITE_CANTOPEN;
            }
        }
    }

    // SAFETY: SQLite set aside HEADER + worst-case padding + szOsFile bytes.
    // Write a null pMethods before delegating, as required on a base failure.
    let raw = unsafe { out.cast::<u8>().add(HEADER) };
    let original = unsafe { raw.add(raw.align_offset(ALIGNMENT)).cast::<sqlite3_file>() };
    let unix = unsafe { base(wrapped) };
    let mut pending = BaseOpen {
        file: original,
        db: db.map(|(db, _)| db.as_ref()),
    };
    unsafe { (*original).pMethods = ptr::null() };
    let mut actual_flags = 0;
    let rc = unsafe {
        ((*unix).xOpen.unwrap_unchecked())(unix, name, original, flags, &mut actual_flags)
    };
    if rc != ffi::SQLITE_OK {
        if let Some((db, _)) = db {
            db.latch(rc);
        }
        return rc;
    }
    if !out_flags.is_null() {
        unsafe { *out_flags = actual_flags };
    }
    if db.is_some()
        && flags & ffi::SQLITE_OPEN_READWRITE != 0
        && actual_flags & ffi::SQLITE_OPEN_READWRITE == 0
    {
        return ffi::SQLITE_CANTOPEN;
    }
    let Some(methods) = (unsafe { (*original).pMethods.as_ref() }).and_then(methods::wrap) else {
        return ffi::SQLITE_CANTOPEN;
    };
    let authority = match db {
        Some((db, kind)) => {
            let Ok(Some(inode)) = db.verify_parent().and_then(|()| db.leaf_inode(kind, true))
            else {
                return ffi::SQLITE_CANTOPEN;
            };
            if before.is_some_and(|before| before != inode) {
                return ffi::SQLITE_CANTOPEN;
            }
            Some(Authority {
                db: Arc::clone(db),
                kind,
                inode,
                first_sync: true,
            })
        }
        None => None,
    };
    unsafe {
        out.cast::<File>().write(File {
            public: sqlite3_file { pMethods: methods },
            base: NonNull::new_unchecked(original),
            authority,
        })
    };
    pending.file = ptr::null_mut();
    ffi::SQLITE_OK
}

struct BaseOpen<'a> {
    file: *mut sqlite3_file,
    db: Option<&'a Database>,
}
impl Drop for BaseOpen<'_> {
    fn drop(&mut self) {
        // SAFETY: if base xOpen installed pMethods, SQLite's public contract
        // makes us responsible for xClose even if xOpen returned failure.
        unsafe {
            if let Some(file) = self.file.as_ref()
                && let Some(methods) = file.pMethods.as_ref()
                && let Some(close) = methods.xClose
            {
                let rc = close(self.file);
                if let Some(db) = self.db {
                    db.latch(rc);
                }
            }
        }
    }
}

unsafe extern "C" fn delete(
    _wrapped: *mut sqlite3_vfs,
    name: *const c_char,
    _sync_dir: c_int,
) -> c_int {
    let mut owner = None;
    let result = catch_unwind(AssertUnwindSafe(|| {
        let Some((db, kind)) =
            (unsafe { (!name.is_null()).then(|| CStr::from_ptr(name)) }).and_then(Database::lookup)
        else {
            return ffi::SQLITE_IOERR_DELETE;
        };
        let db = owner.insert(db);
        db.checked_io(|| {
            if kind == Kind::Database
                || db
                    .verify_parent()
                    .and_then(|()| db.verify_leaf(kind, false))
                    .is_err()
                || publication_fault::before("sqlite.strict.delete.unlink").is_err()
            {
                return ffi::SQLITE_IOERR_DELETE;
            }
            // SQLite's arguments identify the exact enrolled private leaf.
            // Delete relative to the held parent, not through an ambient path.
            let deleted = match rustix::fs::unlinkat(
                &db.parent,
                &db.leaves[kind as usize],
                rustix::fs::AtFlags::empty(),
            ) {
                Ok(()) => ffi::SQLITE_OK,
                Err(rustix::io::Errno::NOENT) => ffi::SQLITE_IOERR_DELETE_NOENT,
                Err(_) => return ffi::SQLITE_IOERR_DELETE,
            };
            // Rebarrier NOENT: a previous try may have removed the name but failed
            // to persist that absence. Preserve the base result only after success.
            let rc = db.barrier(
                true,
                "sqlite.strict.delete.directory-sync",
                "sqlite.strict.delete.device-sync",
            );
            if rc == ffi::SQLITE_OK { deleted } else { rc }
        })
    }));
    match result {
        Ok(rc) => rc,
        Err(payload) => {
            std::mem::forget(payload);
            panic_status(owner.as_deref())
        }
    }
}
