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

/// A named site for child-process publication tests, without changing the
/// ordinal checkpoints used by in-process returned-error matrices.
#[inline]
pub(crate) fn before_named_barrier(_site: &'static str) -> io::Result<()> {
    #[cfg(any(test, feature = "publication-test-faults"))]
    return enabled::before_named_barrier(_site);
    #[cfg(not(any(test, feature = "publication-test-faults")))]
    Ok(())
}

#[cfg(test)]
pub(crate) use enabled::capture_named;
#[cfg(any(test, feature = "publication-test-faults"))]
pub use enabled::{capture, capture_many};

#[cfg(any(test, feature = "publication-test-faults"))]
mod enabled {
    use std::{
        cell::RefCell,
        io,
        sync::{
            OnceLock,
            atomic::{AtomicBool, Ordering},
        },
    };

    struct NamedFailure {
        site: String,
        errno: i32,
        used: AtomicBool,
    }

    fn fail_named(failure: &NamedFailure, site: &str) -> io::Result<()> {
        if failure.site == site && !failure.used.swap(true, Ordering::Relaxed) {
            return Err(io::Error::from_raw_os_error(failure.errno));
        }
        Ok(())
    }

    pub(super) fn before_named_barrier(site: &'static str) -> io::Result<()> {
        static FAILURE: OnceLock<Option<NamedFailure>> = OnceLock::new();
        let failure = FAILURE.get_or_init(|| {
            let site = std::env::var("WHEAT_PUBLICATION_TEST_FAIL_BARRIER").ok()?;
            let errno = std::env::var("WHEAT_PUBLICATION_TEST_FAIL_ERRNO")
                .ok()?
                .parse::<i32>()
                .ok()?;
            (errno > 0 && !site.is_empty()).then_some(NamedFailure {
                site,
                errno,
                used: AtomicBool::new(false),
            })
        });
        failure
            .as_ref()
            .map_or(Ok(()), |failure| fail_named(failure, site))
    }

    #[test]
    fn named_barrier_injects_requested_errno_once_without_consuming_other_sites() {
        let failure = NamedFailure {
            site: "test.stage".into(),
            errno: libc::ENOSPC,
            used: AtomicBool::new(false),
        };
        fail_named(&failure, "test.intent").unwrap();
        assert_eq!(
            fail_named(&failure, "test.stage")
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENOSPC)
        );
        fail_named(&failure, "test.stage").unwrap();
    }

    struct Capture {
        fail_at: Vec<usize>,
        fail_site: Option<&'static str>,
        sites: Vec<&'static str>,
    }

    thread_local! {
        static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
    }

    pub(super) fn before(site: &'static str) -> io::Result<()> {
        CAPTURE.with_borrow_mut(|active| {
            let Some(active) = active else { return Ok(()) };
            let fail_site = active.fail_site == Some(site);
            if fail_site {
                active.fail_site = None;
            }
            let fail = fail_site || active.fail_at.binary_search(&active.sites.len()).is_ok();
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
        capture_with(fail_at, None, run)
    }

    #[cfg(test)]
    pub(crate) fn capture_named<T>(
        site: &'static str,
        run: impl FnOnce() -> T,
    ) -> (T, Vec<&'static str>) {
        capture_with(&[], Some(site), run)
    }

    fn capture_with<T>(
        fail_at: &[usize],
        fail_site: Option<&'static str>,
        run: impl FnOnce() -> T,
    ) -> (T, Vec<&'static str>) {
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
                fail_site,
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
    fn named_capture_fails_only_the_first_matching_site() {
        let (results, sites) = super::capture_named("barrier", || {
            ["unrelated", "barrier", "barrier"].map(|site| super::before(site).is_ok())
        });
        assert_eq!(results, [true, false, true]);
        assert_eq!(sites, ["unrelated", "barrier", "barrier"]);
    }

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
