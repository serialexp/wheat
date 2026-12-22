//! Structured test evidence for a held publication boundary. It is kept out of
//! ordinary binaries, and never changes the outcome of a publication.

use std::fs::Metadata;

pub(crate) struct BarrierTrace {
    #[cfg(any(test, feature = "publication-test-faults"))]
    evidence: Option<enabled::Evidence>,
}

impl BarrierTrace {
    #[inline]
    pub(crate) fn new(site: &'static str, device: u64, inode: u64) -> Self {
        #[cfg(any(test, feature = "publication-test-faults"))]
        return Self {
            evidence: enabled::Evidence::new(site, device, inode),
        };
        #[cfg(not(any(test, feature = "publication-test-faults")))]
        {
            let _ = (site, device, inode);
            Self {}
        }
    }

    #[inline]
    pub(crate) fn record(&self, phase: &'static str, directory: Option<&Metadata>) {
        #[cfg(any(test, feature = "publication-test-faults"))]
        if let Some(evidence) = &self.evidence {
            evidence.record(phase, directory);
        }
        let _ = (phase, directory);
    }

    pub(crate) fn directory_synced(&self, directory: &Metadata) {
        self.record("directory-synced", Some(directory));
    }

    pub(crate) fn finished(&self) {
        self.record("finished", None);
    }
}

#[cfg(any(test, feature = "publication-test-faults"))]
mod enabled {
    use std::{
        fs::{File, Metadata, OpenOptions},
        io::Write,
        path::PathBuf,
        sync::{
            Mutex, OnceLock,
            atomic::{AtomicU64, Ordering},
        },
    };

    const AUDIT_DIRECTORY: &str = "WHEAT_PUBLICATION_TEST_TRACE_DIR";
    static TRACE: OnceLock<Option<Mutex<File>>> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn trace() -> Option<&'static Mutex<File>> {
        TRACE
            .get_or_init(|| {
                let path = std::env::var_os(AUDIT_DIRECTORY).map(PathBuf::from)?;
                assert!(
                    path.is_absolute(),
                    "publication test trace needs an absolute directory"
                );
                let path = path.join(format!("{}.barriers.tsv", std::process::id()));
                let file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(path)
                    .expect("create publication test trace in an empty test-owned directory");
                Some(Mutex::new(file))
            })
            .as_ref()
    }

    pub(super) struct Evidence {
        sequence: u64,
        site: &'static str,
        witness_device: u64,
        witness_inode: u64,
    }

    impl Evidence {
        pub(super) fn new(site: &'static str, device: u64, inode: u64) -> Option<Self> {
            trace()?;
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let evidence = Self {
                sequence,
                site,
                witness_device: device,
                witness_inode: inode,
            };
            evidence.record("open", None);
            Some(evidence)
        }

        pub(super) fn record(&self, phase: &'static str, directory: Option<&Metadata>) {
            let (directory_device, directory_inode) = match directory {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Some(metadata) => {
                    use std::os::unix::fs::MetadataExt;
                    (metadata.dev(), metadata.ino())
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                Some(_) => (0, 0),
                None => (0, 0),
            };
            let mut trace = trace()
                .expect("evidence without a recorder")
                .lock()
                .unwrap();
            writeln!(
                trace,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                self.sequence,
                self.site,
                phase,
                self.witness_device,
                self.witness_inode,
                directory_device,
                directory_inode
            )
            .expect("write publication test evidence");
        }
    }
}
