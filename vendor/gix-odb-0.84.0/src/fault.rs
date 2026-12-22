//! Test-only filesystem fault plans scoped to a unique fixture path, including worker threads.
use std::{io, path::Path};

/// Logical I/O boundaries, including mapped reads (not individual page faults).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Site {
    IndexOpen,
    IndexRead,
    IndexStat,
    PackOpen,
    PackRead,
    PackStat,
    LooseOpen,
    LooseRead,
    LooseStat,
    DirectoryOpen,
    DirectoryEntry,
    BeforePackLock,
}

#[cfg(feature = "gothab-test-faults")]
mod enabled {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
    };
    type Hook = Box<dyn FnOnce(&Path, Site) + Send>;
    struct Plan {
        root: PathBuf,
        site: Option<Site>,
        nth: usize,
        errno: Option<i32>,
        seen: AtomicUsize,
        fired: Mutex<Option<Site>>,
        hook: Mutex<Option<Hook>>,
    }
    static PLANS: Mutex<Vec<Arc<Plan>>> = Mutex::new(Vec::new());

    /// One-shot failure on the Nth matching event (1-based); drop before verifying state.
    pub struct Fault(Arc<Plan>);
    impl Fault {
        pub fn nth(root: &Path, nth: usize, errno: i32) -> Self {
            Self::install(root, None, nth, Some(errno), None)
        }
        pub fn at(root: &Path, site: Site, nth: usize, errno: i32) -> Self {
            Self::install(root, Some(site), nth, Some(errno), None)
        }
        pub fn pause(
            root: &Path,
            site: Site,
            nth: usize,
            hook: impl FnOnce(&Path, Site) + Send + 'static,
        ) -> Self {
            Self::install(root, Some(site), nth, None, Some(Box::new(hook)))
        }
        fn install(
            root: &Path,
            site: Option<Site>,
            nth: usize,
            errno: Option<i32>,
            hook: Option<Hook>,
        ) -> Self {
            assert!(nth > 0 && root.is_absolute() && root.parent().is_some());
            let plan = Arc::new(Plan {
                root: root.into(),
                site,
                nth,
                errno,
                seen: AtomicUsize::new(0),
                fired: Mutex::new(None),
                hook: Mutex::new(hook),
            });
            let mut plans = PLANS.lock().unwrap();
            let overlaps = plans
                .iter()
                .any(|p| root.starts_with(&p.root) || p.root.starts_with(root));
            if overlaps {
                drop(plans);
                panic!("overlapping ODB fault fixture: {root:?}");
            }
            plans.push(plan.clone());
            Self(plan)
        }
        pub fn fired(&self) -> Option<Site> {
            *self.0.fired.lock().unwrap()
        }
        pub fn seen(&self) -> usize {
            self.0.seen.load(SeqCst)
        }
    }
    impl Drop for Fault {
        fn drop(&mut self) {
            PLANS.lock().unwrap().retain(|p| !Arc::ptr_eq(p, &self.0));
        }
    }
    pub fn check(path: &Path, site: Site) -> io::Result<()> {
        let plan = PLANS
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.site.is_none_or(|s| s == site) && path.starts_with(&p.root))
            .cloned();
        if let Some(plan) = plan {
            if plan.seen.fetch_add(1, SeqCst) + 1 == plan.nth {
                *plan.fired.lock().unwrap() = Some(site);
                let hook = plan.hook.lock().unwrap().take();
                if let Some(hook) = hook {
                    hook(path, site);
                }
                if let Some(errno) = plan.errno {
                    return Err(io::Error::from_raw_os_error(errno));
                }
            }
        }
        Ok(())
    }
    /// Async version of `sweep` for worker-thread and RPC paths.
    pub async fn sweep_async<F: std::future::Future<Output = Option<Site>>>(
        mut run: impl FnMut(usize) -> F,
    ) -> usize {
        for nth in 1..=4096 {
            if run(nth).await.is_none() {
                assert!(nth > 1, "no ODB boundary exercised");
                return nth - 1;
            }
        }
        panic!("ODB sweep exceeded its fixture budget")
    }
    /// Repeat with a fresh fixture per ordinal. Stop at the first unfired control.
    pub fn sweep(mut run: impl FnMut(usize) -> Option<Site>) -> usize {
        for nth in 1..=4096 {
            if run(nth).is_none() {
                assert!(nth > 1, "no ODB boundary exercised");
                return nth - 1;
            }
        }
        panic!("ODB sweep exceeded its fixture budget")
    }
}
#[cfg(feature = "gothab-test-faults")]
pub use enabled::check;
#[cfg(feature = "gothab-test-faults")]
pub use enabled::{Fault, sweep, sweep_async};
#[cfg(not(feature = "gothab-test-faults"))]
#[inline(always)]
pub fn check(_: &Path, _: Site) -> io::Result<()> {
    Ok(())
}
