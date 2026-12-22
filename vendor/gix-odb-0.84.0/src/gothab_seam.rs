//! Gothab: seams for tests that need something to happen at the one moment a
//! lookup is exposed to it.
//!
//! [`before_loose_open()`]: between finding a loose file and opening it. The
//! hook is installed per thread and called with the id of every loose object
//! the dynamic store is about to open.
//!
//! [`after_index_slot_taken()`]: between a thread taking a pack index to load
//! and loading it, which is when other threads find nothing left to load.
//!
//! Without a hook each is one thread-local read beside a file open.

use std::cell::RefCell;

type Hook = Box<dyn FnMut(&gix_hash::oid)>;

thread_local! {
    static BEFORE_LOOSE_OPEN: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

/// Call `hook` on this thread before each loose object is opened, until [`clear()`] is called.
pub fn before_loose_open(hook: impl FnMut(&gix_hash::oid) + 'static) {
    BEFORE_LOOSE_OPEN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

/// Remove this thread's hooks.
pub fn clear() {
    BEFORE_LOOSE_OPEN.with(|slot| *slot.borrow_mut() = None);
    AFTER_INDEX_SLOT_TAKEN.with(|slot| *slot.borrow_mut() = None);
    BEFORE_INDEX_RESCAN.with(|slot| *slot.borrow_mut() = None);
}

pub(crate) fn fire(id: &gix_hash::oid) {
    // The hook is taken out while it runs, so a lookup it makes itself doesn't re-enter it.
    let Some(mut hook) = BEFORE_LOOSE_OPEN.with(|slot| slot.borrow_mut().take()) else {
        return;
    };
    hook(id);
    BEFORE_LOOSE_OPEN.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(hook);
        }
    });
}
type SlotHook = Box<dyn FnMut()>;

thread_local! {
    static AFTER_INDEX_SLOT_TAKEN: RefCell<Option<SlotHook>> = const { RefCell::new(None) };
}

/// Call `hook` on this thread each time it has taken a pack index to load and has not loaded it
/// yet, until [`clear()`] is called.
pub fn after_index_slot_taken(hook: impl FnMut() + 'static) {
    AFTER_INDEX_SLOT_TAKEN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

pub(crate) fn fire_index_slot_taken() {
    let Some(mut hook) = AFTER_INDEX_SLOT_TAKEN.with(|slot| slot.borrow_mut().take()) else {
        return;
    };
    hook();
    AFTER_INDEX_SLOT_TAKEN.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(hook);
        }
    });
}
// Compile away the instrumentation in regular builds. Thread-local counters
// measure only the benchmark's own lookup, including uncontended mutexes.
thread_local! {
    static LOCKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static CHECKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Dynamic store write mutex acquisitions on this benchmark thread.
pub fn lock_count() -> u64 { LOCKS.get() }

/// Incomplete inventory flag checks on this benchmark thread.
pub fn incomplete_check_count() -> u64 { CHECKS.get() }

#[inline(always)]
pub(crate) fn count_lock() {
    if option_env!("GOTHAB_ODB_BENCH_COUNTERS").is_some() {
        LOCKS.set(LOCKS.get() + 1);
    }
}

#[inline(always)]
pub(crate) fn count_check() {
    if option_env!("GOTHAB_ODB_BENCH_COUNTERS").is_some() {
        CHECKS.set(CHECKS.get() + 1);
    }
}
thread_local! {
    static BEFORE_INDEX_RESCAN: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// Pause after ENOENT consumed an index slot, before refreshing the inventory.
pub fn before_index_rescan(hook: impl FnOnce() + 'static) {
    BEFORE_INDEX_RESCAN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

pub(crate) fn fire_before_index_rescan() {
    if let Some(hook) = BEFORE_INDEX_RESCAN.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
}
