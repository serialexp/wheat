//! OS boundary for repository namespace operations. Opens each directory component
//! without following symlinks, then uses single-component names relative to the
//! live parent handle. Paths kept by higher layers are diagnostics and payload APIs,
//! never the authority for a namespace mutation.

use std::{ffi::OsStr, fs::File, io, path::Path};

#[derive(Debug, thiserror::Error)]
#[error("private store file has multiple links")]
pub(crate) struct PrivateFileMultipleLinks;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform {
    use super::*;
    use std::{
        os::{
            fd::{AsFd, BorrowedFd},
            unix::{ffi::OsStrExt, fs::MetadataExt},
        },
        path::Component,
    };

    use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags};

    use crate::sync_directory_handle;

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const LOCK_FLAGS: OFlags = OFlags::RDWR.union(OFlags::CREATE);
    const CREATE_FLAGS: OFlags = OFlags::WRONLY.union(OFlags::CREATE).union(OFlags::EXCL);
    pub(super) const CREATE_RW_FLAGS: OFlags =
        OFlags::RDWR.union(OFlags::CREATE).union(OFlags::EXCL);

    #[cfg(target_os = "macos")]
    pub(super) fn macos_system_alias(path: &Path) -> bool {
        ["/tmp", "/var", "/etc"]
            .iter()
            .any(|alias| path.starts_with(alias))
    }

    fn component(name: &OsStr) -> io::Result<&OsStr> {
        let bytes = name.as_encoded_bytes();
        if bytes.is_empty() || matches!(bytes, b"." | b"..") || bytes.contains(&b'/') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(name)
    }

    fn open_file(parent: BorrowedFd<'_>, name: &OsStr, flags: OFlags) -> io::Result<File> {
        // NONBLOCK makes rejecting a special file safe even for a FIFO.
        let fd = fs::openat(
            parent,
            component(name)?,
            flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::from_raw_mode(0o600),
        )?;
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(file)
    }

    pub(crate) enum WalkEntry<'a> {
        Directory {
            #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
            directory: BorrowedFd<'a>,
            parent: Option<(BorrowedFd<'a>, &'a OsStr)>,
        },
        Other {
            parent: BorrowedFd<'a>,
            name: &'a OsStr,
        },
        File {
            parent: BorrowedFd<'a>,
            name: &'a OsStr,
        },
    }

    impl WalkEntry<'_> {
        #[cfg(target_os = "macos")]
        pub(crate) fn sync(self, device: Option<u64>) -> io::Result<Option<File>> {
            use crate::durability::fsync;
            match self {
                Self::Directory { directory, .. } => {
                    // The walker checks the held directory before descending.
                    fsync(directory)?;
                    Ok(None)
                }
                Self::File { parent, name } => {
                    let file = open_file(parent, name, OFlags::RDONLY)?;
                    check_volume(file.as_fd(), device)?;
                    fsync(&file)?;
                    Ok(Some(file))
                }
                Self::Other { parent, name } => {
                    let metadata = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
                    if FileType::from_raw_mode(metadata.st_mode) != FileType::Symlink {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    // Sync the containing directory, not the symlink target.
                    Ok(None)
                }
            }
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        pub(crate) fn read_private_file(&self) -> io::Result<File> {
            let Self::File { parent, name } = self else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let file = open_file(*parent, name, OFlags::RDONLY)?;
            if file.metadata()?.nlink() != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    PrivateFileMultipleLinks,
                ));
            }
            Ok(file)
        }

        pub(crate) fn file_len(&self) -> io::Result<Option<u64>> {
            let Self::File { parent, name } = self else {
                return Ok(None);
            };
            let stat = fs::statat(parent, *name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Some(stat.st_size as u64))
        }

        pub(crate) fn remove_file(&self) -> io::Result<()> {
            let Self::File { parent, name } = self else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            crate::publication_fault::before("directory.walk-leaf-unlink")?;
            Ok(fs::unlinkat(parent, *name, AtFlags::empty())?)
        }
    }

    #[cfg(target_os = "linux")]
    fn device_number(device: rustix::fs::Dev) -> u64 {
        device
    }

    #[cfg(target_os = "macos")]
    fn device_number(device: rustix::fs::Dev) -> u64 {
        u64::from(device as u32)
    }

    fn check_volume(fd: BorrowedFd<'_>, device: Option<u64>) -> io::Result<()> {
        if let Some(device) = device {
            let actual = device_number(fs::fstat(fd)?.st_dev);
            if actual != device {
                return Err(io::ErrorKind::CrossesDevices.into());
            }
        }
        Ok(())
    }

    #[derive(Debug)]
    pub(crate) struct Directory(pub(crate) File);

    impl Directory {
        /// All publication parents are walked from the OS root or working directory.
        /// macOS exposes its system directories at both `/private` and fixed aliases;
        /// walk the real components for those aliases, not arbitrary symlink targets.
        pub(crate) fn open(path: &Path) -> io::Result<Self> {
            Self::open_path(path, None)
        }

        /// Provision any missing components, without writing through a symlink.
        pub(crate) fn provision(path: &Path) -> io::Result<Self> {
            Self::open_path(path, Some(true))
        }

        /// The caller provides a later durability barrier for the new path.
        pub(super) fn provision_without_sync(path: &Path) -> io::Result<Self> {
            Self::open_path(path, Some(false))
        }

        fn open_path(path: &Path, provision_and_sync: Option<bool>) -> io::Result<Self> {
            let base = if path.is_absolute() { "/" } else { "." };
            let mut directory = Self(fs::open(base, DIR_FLAGS, Mode::empty())?.into());
            #[cfg(target_os = "macos")]
            if macos_system_alias(path) {
                directory = directory.child(OsStr::new("private"))?;
            }
            for component in path.components() {
                let name = match component {
                    Component::Normal(name) => name,
                    Component::RootDir | Component::CurDir => continue,
                    _ => return Err(io::ErrorKind::InvalidInput.into()),
                };
                directory = match provision_and_sync {
                    Some(true) => directory.provision_child(name)?,
                    Some(false) => directory.ensure_child(name)?.0,
                    None => directory.child(name)?,
                };
            }
            Ok(directory)
        }

        pub(crate) fn child(&self, name: &OsStr) -> io::Result<Self> {
            Ok(Self(
                fs::openat(&self.0, component(name)?, DIR_FLAGS, Mode::empty())?.into(),
            ))
        }

        pub(crate) fn provision_child(&self, name: &OsStr) -> io::Result<Self> {
            let (child, created) = self.ensure_child(name)?;
            if created {
                self.sync()?;
            }
            Ok(child)
        }

        pub(super) fn ensure_child(&self, name: &OsStr) -> io::Result<(Self, bool)> {
            match self.child(name) {
                Ok(child) => return Ok((child, false)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let created = match self.mkdir(name) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error),
            };
            Ok((self.child(name)?, created))
        }

        pub(crate) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
            Ok(fs::mkdirat(
                &self.0,
                component(name)?,
                Mode::from_raw_mode(0o777),
            )?)
        }

        pub(crate) fn lock(&self) -> io::Result<()> {
            self.0.lock()
        }

        pub(crate) fn lock_file(&self, name: &OsStr) -> io::Result<File> {
            self.open_private_file(name, LOCK_FLAGS)
        }

        pub(crate) fn open_private_file(&self, name: &OsStr, flags: OFlags) -> io::Result<File> {
            let file = self.open_file(name, flags)?;
            if file.metadata()?.nlink() != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    PrivateFileMultipleLinks,
                ));
            }
            Ok(file)
        }

        pub(crate) fn create_file(&self, name: &OsStr) -> io::Result<File> {
            self.open_file(name, CREATE_FLAGS)
        }

        pub(crate) fn read_file(&self, name: &OsStr) -> io::Result<File> {
            self.open_file(name, OFlags::RDONLY)
        }

        fn open_file(&self, name: &OsStr, flags: OFlags) -> io::Result<File> {
            open_file(self.0.as_fd(), name, flags)
        }

        pub(super) fn has_private_file(&self, name: &OsStr) -> io::Result<bool> {
            self.private_file_len(name).map(|len| len.is_some())
        }

        /// Check type, link count and size on the same leaf without opening it.
        pub(crate) fn private_file_len(&self, name: &OsStr) -> io::Result<Option<u64>> {
            let stat = match fs::statat(&self.0, component(name)?, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "private store entry is not a regular file",
                ));
            }
            if stat.st_nlink != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    PrivateFileMultipleLinks,
                ));
            }
            u64::try_from(stat.st_size)
                .map(Some)
                .map_err(|_| io::ErrorKind::InvalidData.into())
        }

        pub(super) fn verify_path(&self, path: &Path) -> io::Result<()> {
            let current = Self::open(path)?;
            let held = fs::fstat(&self.0)?;
            let entered = fs::fstat(&current.0)?;
            if (held.st_dev, held.st_ino) != (entered.st_dev, entered.st_ino) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "path no longer names the held directory",
                ));
            }
            Ok(())
        }

        pub(crate) fn has_file(&self, name: &OsStr) -> io::Result<bool> {
            match fs::statat(&self.0, component(name)?, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => Ok(FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile),
                Err(rustix::io::Errno::NOENT) => Ok(false),
                Err(error) => Err(error.into()),
            }
        }

        /// Reads a regular leaf's length without following links or opening it.
        pub(crate) fn regular_file_len(&self, name: &OsStr) -> io::Result<Option<u64>> {
            match fs::statat(&self.0, component(name)?, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
                    u64::try_from(stat.st_size)
                        .map(Some)
                        .map_err(|_| io::ErrorKind::InvalidData.into())
                }
                Ok(_) => Err(io::ErrorKind::InvalidData.into()),
                Err(rustix::io::Errno::NOENT) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }

        #[cfg(target_os = "macos")]
        pub(crate) fn device(&self) -> io::Result<u64> {
            Ok(device_number(fs::fstat(&self.0)?.st_dev))
        }

        pub(crate) fn contains(&self, name: &OsStr) -> io::Result<bool> {
            match fs::statat(&self.0, component(name)?, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(true),
                Err(rustix::io::Errno::NOENT) => Ok(false),
                Err(error) => Err(error.into()),
            }
        }

        pub(crate) fn names(
            &self,
            mut visit: impl FnMut(&OsStr, bool, bool) -> io::Result<()>,
        ) -> io::Result<()> {
            for entry in Dir::read_from(&self.0)? {
                let entry = entry?;
                let name = entry.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                let kind = match entry.file_type() {
                    FileType::Unknown => FileType::from_raw_mode(
                        fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode,
                    ),
                    kind => kind,
                };
                visit(
                    OsStr::from_bytes(name.to_bytes()),
                    kind == FileType::Directory,
                    kind == FileType::RegularFile,
                )?;
            }
            Ok(())
        }

        pub(crate) fn replace(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
            crate::publication_fault::before("directory.rename-replace")?;
            Ok(fs::renameat(
                &self.0,
                component(from)?,
                &self.0,
                component(to)?,
            )?)
        }

        pub(crate) fn install(
            &self,
            from: &OsStr,
            destination: &Self,
            to: &OsStr,
        ) -> io::Result<()> {
            crate::publication_fault::before("directory.rename-install")?;
            Ok(fs::renameat_with(
                &self.0,
                component(from)?,
                &destination.0,
                component(to)?,
                RenameFlags::NOREPLACE,
            )?)
        }

        pub(crate) fn matches(&self, name: &OsStr, child: &Self) -> io::Result<bool> {
            let entered = fs::statat(&self.0, component(name)?, AtFlags::SYMLINK_NOFOLLOW)?;
            let opened = fs::fstat(&child.0)?;
            Ok(entered.st_dev == opened.st_dev && entered.st_ino == opened.st_ino)
        }

        pub(crate) fn unlink(&self, name: &OsStr) -> io::Result<()> {
            crate::publication_fault::before("directory.leaf-unlink")?;
            Ok(fs::unlinkat(&self.0, component(name)?, AtFlags::empty())?)
        }

        pub(crate) fn walk(
            &self,
            root_depth: usize,
            visit: impl FnMut(&Path, WalkEntry<'_>) -> io::Result<()>,
        ) -> io::Result<()> {
            self.walk_entries(root_depth, false, visit)
        }

        pub(crate) fn walk_checkout(
            &self,
            mut visit: impl FnMut(&Path, WalkEntry<'_>, u64) -> io::Result<()>,
        ) -> io::Result<()> {
            let device = device_number(fs::fstat(&self.0)?.st_dev);
            self.walk_entries_on_volume(0, true, Some(device), |path, entry| {
                visit(path, entry, device)
            })
        }

        fn walk_entries(
            &self,
            root_depth: usize,
            allow_other: bool,
            visit: impl FnMut(&Path, WalkEntry<'_>) -> io::Result<()>,
        ) -> io::Result<()> {
            self.walk_entries_on_volume(root_depth, allow_other, None, visit)
        }

        fn walk_entries_on_volume(
            &self,
            root_depth: usize,
            allow_other: bool,
            device: Option<u64>,
            mut visit: impl FnMut(&Path, WalkEntry<'_>) -> io::Result<()>,
        ) -> io::Result<()> {
            fn walk_stream(
                mut stream: Dir,
                path: &mut std::path::PathBuf,
                depth: usize,
                allow_other: bool,
                device: Option<u64>,
                from: Option<(BorrowedFd<'_>, &OsStr)>,
                visit: &mut impl FnMut(&Path, WalkEntry<'_>) -> io::Result<()>,
            ) -> io::Result<()> {
                check_volume(stream.fd()?, device)?;
                while let Some(entry) = stream.read() {
                    let entry = entry?;
                    let name = entry.file_name();
                    if matches!(name.to_bytes(), b"." | b"..") {
                        continue;
                    }
                    let parent = stream.fd()?;
                    let kind = match entry.file_type() {
                        FileType::Unknown => FileType::from_raw_mode(
                            fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode,
                        ),
                        kind => kind,
                    };
                    let name = OsStr::from_bytes(name.to_bytes());
                    path.push(name);
                    match kind {
                        FileType::Directory => {
                            crate::durability::check_stage_depth(depth + 1).map_err(|error| {
                                io::Error::new(error.kind(), format!("{error}: {}", path.display()))
                            })?;
                            let child =
                                Dir::new(fs::openat(parent, name, DIR_FLAGS, Mode::empty())?)?;
                            walk_stream(
                                child,
                                path,
                                depth + 1,
                                allow_other,
                                device,
                                Some((parent, name)),
                                visit,
                            )?;
                        }
                        FileType::RegularFile => visit(path, WalkEntry::File { parent, name })?,
                        _ if allow_other => visit(path, WalkEntry::Other { parent, name })?,
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "stage entry must be a regular file or directory: {}",
                                    path.display()
                                ),
                            ));
                        }
                    }
                    path.pop();
                }
                visit(
                    path,
                    WalkEntry::Directory {
                        directory: stream.fd()?,
                        parent: from,
                    },
                )
            }

            // Dir owns the opened descriptor; only one stream/handle stays open
            // for each nested directory. Do not duplicate the child handle.
            walk_stream(
                Dir::read_from(&self.0)?,
                &mut std::path::PathBuf::new(),
                root_depth,
                allow_other,
                device,
                None,
                &mut visit,
            )
        }

        pub(crate) fn remove_child(&self, name: &OsStr, child: &Self) -> io::Result<()> {
            self.remove_child_inner(name, child, None)
        }

        /// Removes private payload before dropping the marker that lets a future
        /// sweep recognize a partial removal. The caller holds the name lock.
        pub(crate) fn remove_marked_child(
            &self,
            name: &OsStr,
            child: &Self,
            marker_name: &OsStr,
            marker: &File,
        ) -> io::Result<()> {
            self.remove_child_inner(name, child, Some((marker_name, marker)))
        }

        fn remove_child_inner(
            &self,
            name: &OsStr,
            child: &Self,
            marker: Option<(&OsStr, &File)>,
        ) -> io::Result<()> {
            // Never remove from a replacement directory. Only a hidden stage or
            // already-committed tombstone reaches here, not an authoritative name.
            if !self.matches(name, child)? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // Check depth before unlinking anything so an unsupported tree stays
            // intact, with its marker, for manual recovery. Symlinks are never followed.
            child.walk_checkout(|_, _, _| Ok(()))?;
            child.walk_checkout(|path, entry, _| match entry {
                // Only the marker at the root is special.
                _ if marker.is_some_and(|(name, _)| path == Path::new(name)) => Ok(()),
                WalkEntry::Directory {
                    parent: Some((parent, name)),
                    ..
                } => {
                    crate::publication_fault::before("directory.retired-child-rmdir")?;
                    Ok(fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?)
                }
                WalkEntry::File { parent, name } | WalkEntry::Other { parent, name } => {
                    crate::publication_fault::before("directory.retired-leaf-unlink")?;
                    fs::unlinkat(parent, name, AtFlags::empty())?;
                    #[cfg(test)]
                    tests::after_unlink(path)?;
                    Ok(())
                }
                WalkEntry::Directory { parent: None, .. } => Ok(()),
            })?;
            if let Some((marker_name, _marker)) = marker {
                // Verify the live root is empty except for the marker: do not
                // discard ownership if directory iteration missed an entry.
                child.names(|name, _, _| {
                    if name == marker_name {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::DirectoryNotEmpty.into())
                    }
                })?;
                // Persist the removal of the links from the root to the payload
                // before unlinking its marker. No per-payload-entry sync is needed.
                child.sync()?;
                #[cfg(target_os = "macos")]
                crate::durability::full_sync(_marker)?;
                child.unlink(marker_name)?;
                #[cfg(test)]
                tests::after_unlink(Path::new(marker_name))?;
                // A crash here can leave an empty, unmarked directory. Sweep
                // deliberately leaves it alone rather than claiming ownership.
            }
            self.rmdir(name, child)
        }

        pub(super) fn rmdir(&self, name: &OsStr, child: &Self) -> io::Result<()> {
            if !self.matches(name, child)? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            crate::publication_fault::before("directory.child-rmdir")?;
            Ok(fs::unlinkat(&self.0, component(name)?, AtFlags::REMOVEDIR)?)
        }

        pub(crate) fn sync(&self) -> io::Result<()> {
            sync_directory_handle(&self.0)
        }

        pub(super) fn sync_ancestors(&self) -> io::Result<()> {
            self.visit_ancestors(false, sync_directory_handle)
        }

        pub(crate) fn visit_ancestors(
            &self,
            same_volume: bool,
            mut visit: impl FnMut(&File) -> io::Result<()>,
        ) -> io::Result<()> {
            let mut current = self.0.try_clone()?;
            // Bound recovery even if a cooperating caller moves the root during the walk.
            for _ in 0..1024 {
                visit(&current)?;
                let parent: File = fs::openat(&current, "..", DIR_FLAGS, Mode::empty())?.into();
                let a = fs::fstat(&current)?;
                let b = fs::fstat(&parent)?;
                if (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
                    || (same_volume && a.st_dev != b.st_dev)
                {
                    return Ok(());
                }
                current = parent;
            }
            Err(io::Error::other(
                "store ancestor walk did not reach the root",
            ))
        }

        pub(crate) fn file(&self) -> &File {
            &self.0
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::repository_directory::{MARKER_NAME, sweep, write_marker};
        use std::cell::Cell;

        thread_local! {
            static INTERRUPT_AFTER_UNLINK: Cell<Option<&'static str>> = const { Cell::new(None) };
        }

        pub(super) fn after_unlink(path: &Path) -> io::Result<()> {
            INTERRUPT_AFTER_UNLINK.with(|trigger| {
                if trigger
                    .get()
                    .is_some_and(|trigger| path == Path::new(trigger))
                {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            })
        }

        #[test]
        fn interrupted_repository_sweep_keeps_marker_until_payload_is_gone() {
            use std::fs;

            for candidate in [".repo.wheat-stage-1.tmp", ".repo.wheat-deleted-1.tmp"] {
                let temp = tempfile::tempdir().unwrap();
                let path = temp.path().join(candidate);
                fs::create_dir(&path).unwrap();
                let parent = Directory::open(temp.path()).unwrap();
                let child = parent.child(OsStr::new(candidate)).unwrap();
                write_marker(&child).unwrap();
                fs::create_dir(path.join("storage")).unwrap();
                fs::write(path.join("storage/stage.marker"), b"ordinary payload").unwrap();
                fs::write(path.join("repository.head"), b"ordinary payload").unwrap();

                let repo = OsStr::new("repo");
                let interrupted_sweep = |at| {
                    INTERRUPT_AFTER_UNLINK.set(Some(at));
                    let error = sweep(&parent, repo).unwrap_err();
                    INTERRUPT_AFTER_UNLINK.set(None);
                    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
                };
                interrupted_sweep("storage/stage.marker");
                assert!(
                    path.join(MARKER_NAME).is_file(),
                    "partly swept payload lost its marker"
                );
                assert!(!path.join("storage/stage.marker").exists());
                sweep(&parent, repo).unwrap();
                assert!(
                    !path.exists(),
                    "the next sweep must finish the interrupted removal"
                );
            }
        }

        #[test]
        fn interrupted_repository_sweep_after_marker_unlink_leaves_only_empty_shell() {
            use std::fs;

            let temp = tempfile::tempdir().unwrap();
            let candidate = ".repo.wheat-deleted-1.tmp";
            let path = temp.path().join(candidate);
            fs::create_dir(&path).unwrap();
            let parent = Directory::open(temp.path()).unwrap();
            let child = parent.child(OsStr::new(candidate)).unwrap();
            write_marker(&child).unwrap();
            fs::create_dir(path.join("storage")).unwrap();
            fs::write(path.join("storage/payload"), b"ordinary payload").unwrap();
            // Directory iteration order is unspecified. Use a wide fixture so
            // a marker that is not explicitly deferred can precede payload.
            for i in 0..64 {
                fs::write(path.join(format!("payload-{i:02}")), b"ordinary payload").unwrap();
            }

            let repo = OsStr::new("repo");
            INTERRUPT_AFTER_UNLINK.set(Some(MARKER_NAME));
            let error = sweep(&parent, repo).unwrap_err();
            INTERRUPT_AFTER_UNLINK.set(None);
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert!(
                fs::read_dir(&path).unwrap().next().is_none(),
                "payload outlived marker"
            );
            sweep(&parent, repo).unwrap();
            assert!(path.is_dir(), "an unmarked directory must not be swept");
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;

    #[allow(dead_code)] // No directory walker is available on this platform.
    pub(crate) enum WalkEntry<'a> {
        Directory { directory: &'a () },
        File {},
    }

    impl WalkEntry<'_> {
        pub(crate) fn file_len(&self) -> io::Result<Option<u64>> {
            unsupported()
        }
        pub(crate) fn remove_file(&self) -> io::Result<()> {
            unsupported()
        }
    }

    #[derive(Debug)]
    pub(crate) struct Directory;

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "repository namespace mutations require Linux or macOS",
        ))
    }

    impl Directory {
        pub(crate) fn open(_: &Path) -> io::Result<Self> {
            unsupported()
        }
        pub(crate) fn provision(_: &Path) -> io::Result<Self> {
            unsupported()
        }
        pub(crate) fn child(&self, _: &OsStr) -> io::Result<Self> {
            unsupported()
        }
        pub(crate) fn provision_child(&self, _: &OsStr) -> io::Result<Self> {
            unsupported()
        }
        pub(crate) fn mkdir(&self, _: &OsStr) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn lock(&self) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn lock_file(&self, _: &OsStr) -> io::Result<File> {
            unsupported()
        }
        pub(crate) fn create_file(&self, _: &OsStr) -> io::Result<File> {
            unsupported()
        }
        pub(crate) fn read_file(&self, _: &OsStr) -> io::Result<File> {
            unsupported()
        }
        pub(crate) fn has_file(&self, _: &OsStr) -> io::Result<bool> {
            unsupported()
        }
        pub(crate) fn contains(&self, _: &OsStr) -> io::Result<bool> {
            unsupported()
        }
        pub(crate) fn names(
            &self,
            _: impl FnMut(&OsStr, bool, bool) -> io::Result<()>,
        ) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn replace(&self, _: &OsStr, _: &OsStr) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn install(&self, _: &OsStr, _: &Self, _: &OsStr) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn matches(&self, _: &OsStr, _: &Self) -> io::Result<bool> {
            unsupported()
        }
        pub(crate) fn unlink(&self, _: &OsStr) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn remove_child(&self, _: &OsStr, _: &Self) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn remove_marked_child(
            &self,
            _: &OsStr,
            _: &Self,
            _: &OsStr,
            _: &File,
        ) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn sync(&self) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn walk(
            &self,
            _: usize,
            _: impl FnMut(&Path, WalkEntry<'_>) -> io::Result<()>,
        ) -> io::Result<()> {
            unsupported()
        }
    }
}

pub(crate) use platform::{Directory, WalkEntry};

/// Private backend directory for opens of derived writable leaves. On Unix,
/// each open is relative to a held directory and never follows the leaf.
/// Other targets retain the server backend's pathname implementation.
#[derive(Debug)]
pub struct PrivateDirectory {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    directory: Directory,
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    path: std::path::PathBuf,
}

impl PrivateDirectory {
    /// Adopt an already held directory without reopening its pathname.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn from_held(directory: Directory) -> Self {
        Self { directory }
    }

    pub fn open(path: &Path, create: bool) -> io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let directory = if create {
                Directory::provision(path)?
            } else {
                Directory::open(path)?
            };
            Ok(Self { directory })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            if create {
                std::fs::create_dir_all(path)?;
            }
            Ok(Self {
                path: path.to_owned(),
            })
        }
    }

    /// Provision missing components without syncing; the caller must provide the
    /// durability barrier before publishing the newly created namespace.
    pub fn provision_without_sync(path: &Path) -> io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            Ok(Self {
                directory: Directory::provision_without_sync(path)?,
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        Self::open(path, true)
    }

    /// Ensure a catalog child exists, without syncing before the caller's barrier.
    pub(crate) fn ensure_child(&self, name: &OsStr) -> io::Result<(Self, bool)> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let (directory, created) = self.directory.ensure_child(name)?;
            Ok((Self { directory }, created))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let path = self.path.join(name);
            let created = match std::fs::create_dir(&path) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {
                    false
                }
                Err(error) => return Err(error),
            };
            Ok((Self { path }, created))
        }
    }

    /// Permit absence or a singly linked regular leaf. Use metadata only:
    /// closing a separate descriptor to a SQLite inode can drop its POSIX locks.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn has_private_file(&self, name: &OsStr) -> io::Result<bool> {
        self.directory.has_private_file(name)
    }

    /// Compare the live SQLite leaf with its retained descriptor without
    /// opening/closing an extra fd, which can release SQLite's locks.
    pub(crate) fn verify_private_file(&self, name: &OsStr, witness: &File) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use rustix::fs::{self, AtFlags, FileType};
            let entered = fs::statat(self.as_fd(), name, AtFlags::SYMLINK_NOFOLLOW)?;
            let opened = fs::fstat(witness)?;
            if FileType::from_raw_mode(entered.st_mode) != FileType::RegularFile
                || entered.st_nlink != 1
                || (entered.st_dev, entered.st_ino) != (opened.st_dev, opened.st_ino)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "private mark file changed",
                ));
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = (self, name, witness);
        Ok(())
    }

    /// Use the same fixed macOS aliases as the descriptor walk. A library's
    /// no-follow pathname open would otherwise reject `/var`, `/tmp` or `/etc`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn dependency_path(path: &Path) -> std::borrow::Cow<'_, Path> {
        #[cfg(target_os = "macos")]
        if platform::macos_system_alias(path) {
            return std::borrow::Cow::Owned(
                Path::new("/private")
                    .join(path.strip_prefix("/").expect("system alias is absolute")),
            );
        }
        std::borrow::Cow::Borrowed(path)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn held(&self) -> &Directory {
        &self.directory
    }

    /// Borrow the held directory for a descriptor-based process handoff.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.directory.0)
    }

    /// Check that a pathname handoff still names this directory.
    pub fn verify_path(&self, path: &Path) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.verify_path(path)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = path;
            Ok(())
        }
    }

    /// Open an existing child directory without following its leaf.
    pub fn open_child(&self, name: &OsStr) -> io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            Ok(Self {
                directory: self.directory.child(name)?,
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let path = self.path.join(name);
            if !std::fs::symlink_metadata(&path)?.is_dir() {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            Ok(Self { path })
        }
    }

    /// Publish a newly built child directory without replacing another entry.
    pub fn install_directory(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.install(from, to)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            std::fs::rename(self.path.join(from), self.path.join(to))
        }
    }

    /// Remove an abandoned child after checking the held stage identity.
    pub fn remove_directory(&self, name: &OsStr, stage: &Self) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.remove_child(name, &stage.directory)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = name;
            std::fs::remove_dir_all(&stage.path)
        }
    }

    /// Check that a child name still names the held directory.
    pub(crate) fn verify_child(&self, name: &OsStr, child: &Self) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if !self.directory.matches(name, &child.directory)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = (name, child);
        Ok(())
    }

    /// Remove only the directory entry for a held, empty child.
    pub(crate) fn remove_empty_directory(&self, name: &OsStr, child: &Self) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.rmdir(name, &child.directory)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = name;
            std::fs::remove_dir(&child.path)
        }
    }

    /// Open a lock leaf without truncating it.
    pub fn lock_file(&self, name: &OsStr) -> io::Result<File> {
        if Path::new(name).file_name() != Some(name) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.write_file(name, true)
    }

    /// Open a singly linked regular leaf for reading.
    pub fn read_file(&self, name: &OsStr) -> io::Result<File> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory
                .open_private_file(name, rustix::fs::OFlags::RDONLY)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            File::open(self.path.join(name))
        }
    }

    /// Sync this directory and its parents from the held directory to the filesystem root.
    pub fn sync_ancestors(&self) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return self.directory.sync_ancestors();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let mut ancestor = Some(self.path.as_path());
            while let Some(path) = ancestor {
                let path = if path.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    path
                };
                crate::sync_directory(path)?;
                ancestor = if path == Path::new(".") {
                    None
                } else {
                    path.parent()
                };
            }
            Ok(())
        }
    }

    /// Make every file and directory below here durable; see
    /// [`crate::sync_staged_directory`]. Nothing may write there meanwhile.
    pub(crate) fn sync_tree(&self) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return crate::durability::sync_staged_handle(&self.directory);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        crate::sync_staged_directory(&self.path)
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.sync()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            crate::sync_directory(&self.path)
        }
    }

    pub(crate) fn write_file(&self, name: &OsStr, create: bool) -> io::Result<File> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if create {
                self.directory.lock_file(name)
            } else {
                self.directory
                    .open_private_file(name, rustix::fs::OFlags::RDWR)
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(create)
                .truncate(false)
                .open(self.path.join(name))
        }
    }

    pub fn create_file(&self, name: &OsStr) -> io::Result<File> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.create_file(name)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            File::create_new(self.path.join(name))
        }
    }

    pub(crate) fn create_read_write(&self, name: &OsStr) -> io::Result<File> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory
                .open_private_file(name, platform::CREATE_RW_FLAGS)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(self.path.join(name))
        }
    }

    pub fn provision_child(&self, name: &OsStr, durable: bool) -> io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let directory = match self.directory.child(name) {
                Ok(child) => child,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match self.directory.mkdir(name) {
                        Ok(()) => (),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                        Err(error) => return Err(error),
                    }
                    self.directory.child(name)?
                }
                Err(error) => return Err(error),
            };
            if durable {
                self.sync()?;
            }
            Ok(Self { directory })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let path = self.path.join(name);
            std::fs::create_dir_all(&path)?;
            if durable {
                self.sync()?;
            }
            Ok(Self { path })
        }
    }

    /// Read a regular leaf's length without following links or opening it.
    pub(crate) fn regular_file_len(&self, name: &OsStr) -> io::Result<Option<u64>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.regular_file_len(name)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        match std::fs::symlink_metadata(self.path.join(name)) {
            Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
            Ok(_) => Err(io::ErrorKind::InvalidData.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn names(
        &self,
        #[allow(unused_mut)] mut visit: impl FnMut(&OsStr, bool, bool) -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.names(visit)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            for entry in std::fs::read_dir(&self.path)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                visit(&entry.file_name(), kind.is_dir(), kind.is_file())?;
            }
            Ok(())
        }
    }

    pub(crate) fn install(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        self.install_into(from, self, to)
    }

    /// Install a completed leaf without replacing an existing destination.
    pub fn install_into(&self, from: &OsStr, destination: &Self, to: &OsStr) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.install(from, &destination.directory, to)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let from = self.path.join(from);
            std::fs::hard_link(&from, destination.path.join(to))?;
            std::fs::remove_file(from)
        }
    }

    pub fn create_directory(&self, name: &OsStr) -> io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.mkdir(name)?;
            Ok(Self {
                directory: self.directory.child(name)?,
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let path = self.path.join(name);
            std::fs::create_dir(&path)?;
            Ok(Self { path })
        }
    }

    /// Atomically replace a leaf with another leaf in this directory.
    pub fn replace(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.replace(from, to)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            std::fs::rename(self.path.join(from), self.path.join(to))
        }
    }

    pub(crate) fn reopen_writer(&self, name: &OsStr, expected: &File) -> io::Result<File> {
        let file = self.write_file(name, false)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::fs::MetadataExt;
            let old = expected.metadata()?;
            let new = file.metadata()?;
            if (old.dev(), old.ino()) != (new.dev(), new.ino()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "active segment changed",
                ));
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = expected;
        Ok(file)
    }

    /// Unlink an authenticated leaf only while the name still identifies it.
    pub(crate) fn unlink_open_file(&self, name: &OsStr, expected: &File) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use rustix::fs::{AtFlags, fstat};
            if Path::new(name).file_name() != Some(name) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let opened = fstat(expected)?;
            let live = rustix::fs::statat(&self.directory.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if (opened.st_dev, opened.st_ino) != (live.st_dev, live.st_ino) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = expected;
        self.unlink(name)
    }

    /// Unlink a leaf without following it.
    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.directory.unlink(name)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            std::fs::remove_file(self.path.join(name))
        }
    }
}

/// Opens or creates a private lock file without truncating it. The caller
/// locks the returned handle. On Linux and macOS, `parent` is provisioned and
/// held without following symlinks, and the leaf must be a singly linked
/// regular file. Other platforms use the server backend's pathname fallback.
pub fn open_private_lock_file(parent: &Path, name: &OsStr) -> io::Result<File> {
    // Require the original name to be exactly one normal component; in
    // particular, do not let an absolute name replace the portable parent.
    if Path::new(name).file_name() != Some(name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    PrivateDirectory::open(parent, true)?.lock_file(name)
}

/// Removes a private failed-init stage by its name under an open parent. A
/// replacement directory is never traversed; an overdeep stage is left intact.
/// Callers must prevent concurrent mutation of the stage itself.
pub fn remove_staged_directory(parent: &File, name: &OsStr, stage: &File) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let parent = Directory(parent.try_clone()?);
        let stage = Directory(stage.try_clone()?);
        parent.remove_child(name, &stage)?;
        parent.sync()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (parent, name, stage);
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod lock_file_tests {
    use super::*;

    #[test]
    fn private_lock_file_rejects_non_leaf_names_before_provisioning() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("missing");
        let absolute_name = directory.path().join("elsewhere.lock");
        for name in [
            OsStr::new(""),
            OsStr::new("."),
            OsStr::new(".."),
            OsStr::new("child/lock"),
            OsStr::new("lock/"),
            absolute_name.as_os_str(),
        ] {
            let error = open_private_lock_file(&parent, name).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{name:?}");
        }
        assert!(!parent.exists());
        assert!(!absolute_name.exists());
    }
}
