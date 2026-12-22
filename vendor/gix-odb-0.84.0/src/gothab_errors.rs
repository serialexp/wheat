//! Keep instrumentation out of successful lookups, with no metrics dependency.
use std::{io, sync::OnceLock};

/// A fixed set of labels. No paths or object IDs cross the reporting boundary.
type Observer = fn(&'static str, &io::Error);
static OBSERVER: OnceLock<Observer> = OnceLock::new();

/// Install the process observer at startup. The first registration wins.
pub fn observe(observer: Observer) {
    let _ = OBSERVER.set(observer);
}

#[cold]
pub(crate) fn report(operation: &'static str, err: &io::Error) {
    if let Some(observer) = OBSERVER.get() {
        observer(operation, err);
    }
}
thread_local! {
    static FAILURES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// For synchronous third-party readers that open their own handles and suppress
/// errors. Compare before/after on the same thread, never across an await.
pub fn thread_read_failures() -> u64 {
    FAILURES.get()
}

impl crate::Store {
    /// Compare around a third-party operation using an isolated store, after
    /// joining workers and before publishing. Not an attribution mechanism for shared stores.
    pub fn read_failures(&self) -> u64 {
        self.read_failures.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cold]
    pub(crate) fn record_read_failure(&self) {
        self.read_failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FAILURES.set(FAILURES.get().wrapping_add(1));
    }
}
