//! Returned-error injection immediately before publication syscalls.
//!
//! Unlike process-exit cuts, these fail once and let ordinary error handling
//! and destructors run. Captures are synchronous, scoped to the current thread,
//! and enabled only in tests and explicitly opted-in test dependents.

use std::io;

#[inline]
pub fn before(_site: &'static str) -> io::Result<()> {
    #[cfg(any(test, feature = "publication-test-faults"))]
    return enabled::before(_site);
    #[cfg(not(any(test, feature = "publication-test-faults")))]
    Ok(())
}

#[cfg(any(test, feature = "publication-test-faults"))]
pub use enabled::{capture, capture_many};

#[cfg(any(test, feature = "publication-test-faults"))]
mod enabled {
    use std::{cell::RefCell, io};

    struct Capture {
        fail_at: Vec<usize>,
        sites: Vec<&'static str>,
    }

    thread_local! {
        static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
    }

    pub(super) fn before(site: &'static str) -> io::Result<()> {
        CAPTURE.with_borrow_mut(|active| {
            let Some(active) = active else { return Ok(()) };
            let fail = active.fail_at.binary_search(&active.sites.len()).is_ok();
            active.sites.push(site);
            if fail {
                Err(io::Error::other(format!(
                    "injected publication error: {site}"
                )))
            } else {
                Ok(())
            }
        })
    }

    /// Return the operation result and the sites entered, including the failed
    /// site and any later cleanup. `fail_at` is a zero-based occurrence index.
    pub fn capture<T>(fail_at: Option<usize>, run: impl FnOnce() -> T) -> (T, Vec<&'static str>) {
        capture_many(fail_at.as_slice(), run)
    }

    /// Fail each listed occurrence, including failures during ordinary error cleanup.
    pub fn capture_many<T>(fail_at: &[usize], run: impl FnOnce() -> T) -> (T, Vec<&'static str>) {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                CAPTURE.with(|active| active.take());
            }
        }

        CAPTURE.with_borrow_mut(|active| {
            assert!(active.is_none(), "publication captures cannot nest");
            let mut fail_at = fail_at.to_vec();
            fail_at.sort_unstable();
            *active = Some(Capture {
                fail_at,
                sites: Vec::new(),
            });
        });
        let _reset = Reset;
        let result = run();
        let sites = CAPTURE.with(|active| active.take().expect("active capture").sites);
        (result, sites)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn injects_multiple_returned_errors_in_the_same_operation() {
        let (results, sites) = super::capture_many(&[2, 0, 2], || {
            ["mutation", "error-handler", "retry", "completion"]
                .map(|site| super::before(site).is_ok())
        });
        assert_eq!(results, [false, true, false, true]);
        assert_eq!(sites, ["mutation", "error-handler", "retry", "completion"]);
    }
}
