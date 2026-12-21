//! Native workspace namespace checks. Callers hold the workspace lock and
//! pass already-open parent and control directories. Neither inode identity
//! nor lookup success authenticates a live entry's stored name.

use std::{collections::HashMap, fs::File, io};

use crate::sys::{self, Creation, EntryKind, NameLookup, NamePolicy, OpenFile, Rename};

// One reserved slot under the trusted control directory. A killed or crashed
// process can never accumulate probe directories across calls. There are no
// nested directories, and the caller's path/entry budgets bound the markers.
const PROBE: &str = "workspace-name-probe";
const PROBE_LINK_TARGET: &[u8] = b"wheat-name-probe-unused-target";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LeafKind {
    Regular,
    Executable,
    Symlink,
}

impl LeafKind {
    fn details(self) -> (EntryKind, bool) {
        match self {
            Self::Regular => (EntryKind::Regular, false),
            Self::Executable => (EntryKind::Regular, true),
            // On POSIX the symlink's permission bits do not have meaning.
            Self::Symlink => (EntryKind::Symlink, true),
        }
    }

    fn matches(self, details: (EntryKind, bool)) -> bool {
        if self == Self::Symlink {
            details.0 == EntryKind::Symlink
        } else {
            details == self.details()
        }
    }

    fn create(self, dir: &File, name: &str) -> io::Result<()> {
        if self == Self::Symlink {
            return sys::symlink_at(PROBE_LINK_TARGET, dir, name);
        }
        let file = sys::open_file_at(dir, name, MARKER)?;
        if self == Self::Executable {
            sys::set_probe_permissions(&file, 0o700)?;
        }
        Ok(())
    }
}

const MARKER: OpenFile = OpenFile {
    read: true,
    write: true,
    append: false,
    creation: Creation::New,
    mode: 0o600,
};

pub(crate) struct ParentNamespace<'a> {
    directory: &'a File,
    policy: NamePolicy,
}

impl<'a> ParentNamespace<'a> {
    pub(crate) fn from_directory(directory: &'a File) -> io::Result<Self> {
        Ok(Self {
            directory,
            policy: sys::directory_name_policy(directory)?,
        })
    }

    pub(crate) fn is_byte_exact(&self) -> bool {
        self.policy.lookup == NameLookup::ByteExact
    }

    /// Return the index of the first spelling in each name's equivalence class.
    /// Collisions use the inode of the marker *we* made, never a live inode;
    /// markers are exclusive creates and the scratch has no hard links.
    #[tracing::instrument(level = "debug", skip_all, fields(markers = tracing::field::Empty))]
    pub(crate) fn compare_siblings(
        &self,
        control: &File,
        names: &[&str],
    ) -> io::Result<Vec<usize>> {
        if self.is_byte_exact() {
            let mut first = HashMap::with_capacity(names.len());
            return Ok(names
                .iter()
                .enumerate()
                .map(|(index, &name)| *first.entry(name).or_insert(index))
                .collect());
        }
        if names.is_empty() {
            return Ok(Vec::new());
        }
        self.with_probe(control, |probe| compare_markers(probe, names))
    }

    /// Compare names under a not-yet-created descendant. The supported native
    /// policies are volume-wide (APFS) or copied to new directories on mkdir
    /// (ext4, F2FS and tmpfs casefold); each further level inherits the same
    /// policy. `directory` is the nearest existing ancestor. No other policy
    /// is accepted until its inheritance and scratch modeling are verified.
    pub(crate) fn compare_inherited_siblings(
        &self,
        control: &File,
        names: &[&str],
    ) -> io::Result<Vec<usize>> {
        self.compare_siblings(control, names)
    }

    /// Prove that `from` and `to` are aliases and that a single native call of
    /// the returned mode stores `to`, preserves the kind, and removes `from`.
    /// The executor must independently authenticate live state: Replace is
    /// allowed only when the live exact source exists and the target lookup
    /// refers to the same namespace slot (not merely to the same file inode).
    pub(crate) fn probe_atomic_respelling(
        &self,
        control: &File,
        from: &str,
        to: &str,
        kind: LeafKind,
    ) -> io::Result<Option<Rename>> {
        if self.is_byte_exact() || from == to {
            return Ok(None);
        }
        self.with_probe(control, |probe| {
            kind.create(probe, from)?;
            if probe_spelling(probe, from, to, kind)? != Some(from)
                || sys::entry_kind_at(probe, to)? != Some(kind.details().0)
            {
                return Ok(None);
            }
            for how in [Rename::NoReplace, Rename::Replace] {
                match sys::rename_at(probe, from, probe, to, how) {
                    Ok(()) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::AlreadyExists
                                | io::ErrorKind::InvalidInput
                                | io::ErrorKind::Unsupported
                        ) => {}
                    Err(error) => return Err(error),
                }
                match probe_spelling(probe, from, to, kind)? {
                    Some(name) if name == to => return Ok(Some(how)),
                    Some(name) if name == from => {}
                    _ => return Ok(None),
                }
            }
            Ok(None)
        })
    }

    /// Owned, ordered snapshot for a set of requested byte spellings. On a
    /// probing namespace, visit the directory once and stat only exact hits;
    /// hardlinks are distinct directory entries. Byte-exact parents do no scan.
    #[tracing::instrument(level = "debug", skip_all, fields(entries_read = tracing::field::Empty))]
    pub(crate) fn exact_live_kinds(&self, names: &[&str]) -> io::Result<Vec<Option<EntryKind>>> {
        self.exact_live_kinds_counted(names)
            .map(|(kinds, entries)| {
                tracing::Span::current().record("entries_read", entries);
                kinds
            })
    }

    fn exact_live_kinds_counted(
        &self,
        names: &[&str],
    ) -> io::Result<(Vec<Option<EntryKind>>, usize)> {
        if self.is_byte_exact() || names.is_empty() {
            let kinds = names
                .iter()
                .map(|name| sys::entry_kind_at(self.directory, name))
                .collect::<io::Result<_>>()?;
            return Ok((kinds, 0));
        }
        let mut wanted: HashMap<_, Option<EntryKind>> =
            names.iter().map(|&name| (name, None)).collect();
        let mut read = 0;
        sys::visit_open_directory(self.directory, |name| {
            read += 1;
            if let Some((name, kind)) = name
                .to_str()
                .and_then(|name| wanted.get_mut(name).map(|kind| (name, kind)))
            {
                *kind = sys::entry_kind_at(self.directory, name)?;
                if kind.is_none() {
                    return Err(io::Error::other(
                        "workspace directory entry vanished during spelling check",
                    ));
                }
            }
            Ok(())
        })?;
        Ok((names.iter().map(|name| wanted[name]).collect(), read))
    }

    /// Diagnostic only: find a different stored spelling that aliases this
    /// requested name. Neither error reporting nor hardlinks can authorize a
    /// write. Scan once, keep only the proposed marker and the current trial,
    /// and never round-trip a non-UTF-8 live name through lossy conversion.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(crate) fn stored_alias(
        &self,
        control: &File,
        proposed: &str,
    ) -> io::Result<Option<String>> {
        if self.is_byte_exact() || sys::entry_kind_at(self.directory, proposed)?.is_none() {
            return Ok(None);
        }
        self.with_probe(control, |probe| {
            let _ = sys::open_file_at(probe, proposed, MARKER)?;
            let mut alias = None;
            let mut exact = false;
            sys::visit_open_directory(self.directory, |name| {
                let Some(name) = name.to_str() else {
                    return Ok(());
                };
                if name == proposed {
                    exact = true;
                } else if !exact && alias.is_none() {
                    match sys::open_file_at(probe, name, MARKER) {
                        Ok(file) => {
                            drop(file);
                            sys::remove_file_at(probe, name)?;
                        }
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            alias = Some(name.to_owned());
                        }
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            })?;
            Ok(if exact { None } else { alias })
        })
    }

    fn with_probe<T>(
        &self,
        control: &File,
        check: impl FnOnce(&File) -> io::Result<T>,
    ) -> io::Result<T> {
        // Reject a mount boundary before changing even the control directory.
        if sys::directory_name_policy(control)?.mount != self.policy.mount {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "workspace name probe would cross a mount boundary",
            ));
        }
        cleanup_probe(control)?;
        sys::make_directory_at(control, PROBE, 0o700)?;
        let result = (|| {
            let probe = open_private_probe(control)?
                .ok_or_else(|| io::Error::other("workspace name probe directory vanished"))?;
            sys::match_directory_name_policy(&probe, self.policy)?;
            check(&probe)
        })();
        match (result, cleanup_probe(control)) {
            (result, Ok(())) => result,
            (Ok(_), Err(error)) => Err(error),
            (Err(probe), Err(cleanup)) => Err(io::Error::new(
                probe.kind(),
                format!("{probe}; workspace name probe cleanup failed: {cleanup}"),
            )),
        }
    }
}

fn compare_markers(probe: &File, names: &[&str]) -> io::Result<Vec<usize>> {
    let mut markers = HashMap::with_capacity(names.len());
    let mut marker_ops = 0;
    let result = names
        .iter()
        .enumerate()
        .map(|(index, &name)| {
            marker_ops += 1;
            match sys::open_file_at(probe, name, MARKER) {
                Ok(file) => {
                    if markers
                        .insert(sys::opened_file_number(&file)?, index)
                        .is_some()
                    {
                        return Err(io::Error::other(
                            "workspace name probe reused a live marker identity",
                        ));
                    }
                    Ok(index)
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    marker_ops += 1;
                    markers
                        .get(&sys::probe_file_number_at(probe, name)?)
                        .copied()
                        .ok_or_else(|| {
                            io::Error::other("workspace name probe resolved to an unknown marker")
                        })
                }
                Err(error) => Err(error),
            }
        })
        .collect();
    tracing::Span::current().record("markers", marker_ops);
    result
}

fn probe_spelling<'a>(
    probe: &File,
    from: &'a str,
    to: &'a str,
    kind: LeafKind,
) -> io::Result<Option<&'a str>> {
    let mut seen = None;
    let mut unexpected = false;
    sys::visit_open_directory(probe, |name| {
        let exact = if name == from {
            Some(from)
        } else if name == to {
            Some(to)
        } else {
            None
        };
        if seen.is_some() || exact.is_none() {
            unexpected = true;
        }
        seen = exact;
        Ok(())
    })?;
    if let Some(name) = seen.filter(|_| !unexpected) {
        if sys::entry_details_at(probe, name)?.is_some_and(|details| kind.matches(details)) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

fn open_private_probe(control: &File) -> io::Result<Option<File>> {
    let probe = match sys::open_directory_at(control, PROBE) {
        Ok(probe) => probe,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !sys::is_private_probe_directory(&probe)? || !sys::same_open_mount(control, &probe)? {
        return Err(io::Error::other(
            "refusing unowned workspace name probe directory",
        ));
    }
    Ok(Some(probe))
}

/// Reap at most the one orphan slot, never following links or recurring into
/// directories. Both creation and reaping require the workspace lock.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) fn cleanup_probe(control: &File) -> io::Result<()> {
    let Some(probe) = open_private_probe(control)? else {
        return Ok(());
    };
    sys::visit_open_directory(&probe, |name| {
        let name = name
            .to_str()
            .ok_or_else(|| io::Error::other("invalid workspace name probe entry"))?;
        sys::remove_probe_leaf(&probe, name)
    })?;
    sys::remove_directory_at(control, PROBE)
}
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    struct Fixture {
        tree: tempfile::TempDir,
        directory: File,
        control: File,
    }

    impl Fixture {
        fn new() -> Self {
            let tree = tempfile::tempdir().unwrap();
            let control = tree.path().join(".wheat");
            fs::create_dir(&control).unwrap();
            Self {
                directory: sys::open_directory(tree.path()).unwrap(),
                control: sys::open_directory(&control).unwrap(),
                tree,
            }
        }

        fn path(&self) -> &Path {
            self.tree.path()
        }

        fn namespace(&self) -> ParentNamespace<'_> {
            ParentNamespace::from_directory(&self.directory).unwrap()
        }
    }

    #[test]
    fn native_equivalence_and_respelling_match_the_volume() {
        let fixture = Fixture::new();
        let namespace = fixture.namespace();
        const PAIRS: [(&str, &str); 2] = [("Name", "name"), ("caf\u{e9}", "cafe\u{301}")];
        for (from, to) in PAIRS {
            let native = tempfile::tempdir_in(fixture.path()).unwrap();
            let true_parent = sys::open_directory(native.path()).unwrap();
            let names = [from, "unrelated", to, from];
            LeafKind::Regular.create(&true_parent, from).unwrap();
            let equivalent = sys::entry_kind_at(&true_parent, to).unwrap().is_some();
            if cfg!(target_os = "macos") && from.starts_with("caf") {
                assert!(!namespace.is_byte_exact());
                assert!(
                    equivalent,
                    "APFS normalization must not take the byte-exact fast path"
                );
            }
            let expected = [0, 1, if equivalent { 0 } else { 2 }, 0];
            assert_eq!(
                namespace
                    .compare_siblings(&fixture.control, &names)
                    .unwrap(),
                expected
            );
            assert_eq!(
                namespace
                    .compare_inherited_siblings(&fixture.control, &names)
                    .unwrap(),
                expected
            );
            sys::remove_file_at(&true_parent, from).unwrap();

            for kind in [LeafKind::Regular, LeafKind::Executable, LeafKind::Symlink] {
                let observed = namespace
                    .probe_atomic_respelling(&fixture.control, from, to, kind)
                    .unwrap();
                let expected = if equivalent {
                    let parent = ParentNamespace::from_directory(&true_parent).unwrap();
                    let mut supported = None;
                    for mode in [Rename::NoReplace, Rename::Replace] {
                        kind.create(&true_parent, from).unwrap();
                        let _ = sys::rename_at(&true_parent, from, &true_parent, to, mode);
                        let names = parent.exact_live_kinds(&[from, to]).unwrap();
                        if names == [None, Some(kind.details().0)] {
                            assert!(kind.matches(
                                sys::entry_details_at(&true_parent, to).unwrap().unwrap()
                            ));
                            supported = Some(mode);
                        }
                        sys::remove_file_at(&true_parent, from).unwrap();
                        if supported.is_some() {
                            break;
                        }
                    }
                    supported
                } else {
                    None
                };
                assert_eq!(observed, expected, "pair {from:?} -> {to:?}, {kind:?}");
                assert!(!fixture.path().join(".wheat").join(PROBE).exists());
            }
        }
    }

    #[test]
    fn live_spelling_batches_distinguish_hardlinks_without_repeated_wide_scans() {
        const WIDTH: usize = 4_096;
        let fixture = Fixture::new();
        let root = fixture.path();
        fs::write(root.join("Live"), []).unwrap();
        fs::hard_link(root.join("Live"), root.join("Other")).unwrap();
        fs::create_dir(root.join("Directory")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("Link")).unwrap();
        for index in 0..WIDTH {
            fs::write(root.join(format!("entry-{index}")), []).unwrap();
        }
        let namespace = fixture.namespace();
        let queries = [
            "Live",
            "Other",
            "LIVE",
            "Directory",
            "Link",
            "missing",
            "Live",
        ];
        let (kinds, entries_read) = namespace.exact_live_kinds_counted(&queries).unwrap();
        assert_eq!(
            kinds,
            [
                Some(EntryKind::Regular),
                Some(EntryKind::Regular),
                None,
                Some(EntryKind::Directory),
                Some(EntryKind::Symlink),
                None,
                Some(EntryKind::Regular)
            ]
        );
        assert_eq!(
            entries_read,
            if namespace.is_byte_exact() {
                0
            } else {
                WIDTH + 5
            }
        );
    }

    #[test]
    fn diagnostic_finds_the_stored_alias_not_an_unrelated_hardlink() {
        let fixture = Fixture::new();
        let namespace = fixture.namespace();
        let from = "caf\u{e9}";
        let to = "cafe\u{301}";
        fs::write(fixture.path().join(from), []).unwrap();
        fs::hard_link(fixture.path().join(from), fixture.path().join("other")).unwrap();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            fs::write(
                fixture
                    .path()
                    .join(std::ffi::OsStr::from_bytes(b"invalid-\xff")),
                [],
            )
            .unwrap();
        }
        let expected = sys::entry_kind_at(&fixture.directory, to)
            .unwrap()
            .map(|_| from.to_owned());
        assert_eq!(
            namespace.stored_alias(&fixture.control, to).unwrap(),
            expected
        );
        assert_eq!(
            namespace.stored_alias(&fixture.control, from).unwrap(),
            None
        );
        assert_eq!(
            namespace.stored_alias(&fixture.control, "other").unwrap(),
            None
        );
    }

    #[test]
    fn orphan_cleanup_owns_one_slot_and_refuses_nonprobe_contents() {
        let fixture = Fixture::new();
        let slot = fixture.path().join(".wheat").join(PROBE);
        let outside = fixture.path().join("untouched");
        fs::write(&outside, b"keep me").unwrap();

        sys::make_directory_at(&fixture.control, PROBE, 0o700).unwrap();
        let probe = sys::open_directory_at(&fixture.control, PROBE).unwrap();
        LeafKind::Regular.create(&probe, "old").unwrap();
        LeafKind::Executable.create(&probe, "next").unwrap();
        LeafKind::Symlink.create(&probe, "link").unwrap();
        cleanup_probe(&fixture.control).unwrap();
        cleanup_probe(&fixture.control).unwrap();
        assert!(!slot.exists());

        std::os::unix::fs::symlink(fixture.path(), &slot).unwrap();
        assert!(cleanup_probe(&fixture.control).is_err());
        fs::remove_file(&slot).unwrap();

        fs::create_dir(&slot).unwrap();
        fs::set_permissions(&slot, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(cleanup_probe(&fixture.control).is_err());
        fs::set_permissions(&slot, fs::Permissions::from_mode(0o700)).unwrap();
        fs::hard_link(&outside, slot.join("not-a-marker")).unwrap();
        assert!(cleanup_probe(&fixture.control).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"keep me");
        assert!(slot.join("not-a-marker").exists());
    }

    #[test]
    fn marker_operations_are_linear_and_reopen_no_live_markers() {
        let fixture = Fixture::new();
        let (names, count): (Vec<_>, usize) =
            ((0..8_192).map(|i| format!("marker-{i}")).collect(), 8192);
        let mut input = Vec::with_capacity(count * 2);
        input.extend(names.iter().map(String::as_str));
        input.extend(names.iter().map(String::as_str));
        let classes = compare_markers(&fixture.directory, &input).unwrap();
        assert!(classes.into_iter().eq((0..count).chain(0..count)));
    }
}
