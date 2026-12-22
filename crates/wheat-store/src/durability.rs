use std::{fs::File, io, path::Path};

use crate::directory_fs::{Directory, WalkEntry};

/// Persistence policy for filesystem-backed stores.
///
/// Deferred durability is intended only for an isolated directory that will be
/// committed with [`sync_staged_directory`] before it becomes visible. It does not
/// provide crash-resumable progress while writes are in flight.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Durability {
    #[default]
    Durable,
    Deferred,
}

impl Durability {
    /// Acknowledge file bytes without namespace changes. Keep the original
    /// fsync on Linux and use a single explicit device flush on Darwin.
    pub fn sync_acknowledged_file(self, site: &'static str, file: &File) -> io::Result<()> {
        if self == Self::Deferred {
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        self.sync_file(file)?;
        let barrier = crate::PublicationBarrier::new(site, file)?;
        barrier.file_data_changed();
        barrier.finish()?.acknowledge();
        Ok(())
    }

    pub(crate) fn sync_file(self, file: &File) -> io::Result<()> {
        match self {
            Self::Durable => {
                crate::publication_fault::before("durability.file-sync")?;
                file.sync_all()
            }
            Self::Deferred => Ok(()),
        }
    }
}

/// Syncs an isolated stage before it is renamed into place. All writers must have
/// closed before calling this; the tree must stay unchanged during the sync.
/// A stage contains only regular files and directories, on one filesystem.
/// The caller still needs to sync the rename's parent directories afterwards.
///
/// Linux uses one `syncfs` for the stage's filesystem. macOS syncs each file
/// and then each directory after its descendants, without syncing unrelated trees.
/// All store walks allow up to 16 nested directories below the stage root.
pub fn sync_staged_directory(path: &Path) -> io::Result<()> {
    sync_staged_handle(&crate::directory_fs::Directory::open(path)?)
}

#[cfg(target_os = "linux")]
pub(crate) fn sync_staged_handle(directory: &crate::directory_fs::Directory) -> io::Result<()> {
    sync_filesystem(directory.file())
}

/// Batch staged data on the filesystem identified by an already-open descriptor.
#[cfg(target_os = "linux")]
pub fn sync_filesystem(directory: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    crate::publication_fault::before("durability.stage-filesystem-sync")?;
    // SAFETY: the directory owns the descriptor, which lives through the call.
    let result = unsafe { libc::syncfs(directory.as_raw_fd()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn sync_staged_handle(directory: &crate::directory_fs::Directory) -> io::Result<()> {
    // fsync every vnode through the pinned stage, in postorder, then request a
    // device-cache flush once. A regular file on the stage can issue that flush.
    let mut flush = None;
    directory.walk(0, |_, entry| {
        let file = entry.sync(None)?;
        if flush.is_none() {
            flush = file;
        }
        Ok(())
    })?;
    match flush {
        Some(file) => full_sync(&file),
        None => Ok(()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn sync_staged_handle(_directory: &crate::directory_fs::Directory) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "syncing a staged directory is supported on Linux and macOS",
    ))
}

/// Sync the data and directory entries of a quiesced, held checkout tree. On
/// Darwin symlinks are persisted by syncing their parent without following them.
/// The caller provides the terminal volume flush after the enclosing rename.
#[tracing::instrument(level = "debug", skip_all)]
pub fn sync_staged_checkout(directory: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return sync_filesystem(directory);
    #[cfg(target_os = "macos")]
    return Directory(directory.try_clone()?)
        .walk_checkout(|_, entry, device| entry.sync(Some(device)).map(|_| ()));
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = directory;
        Err(io::ErrorKind::Unsupported.into())
    }
}

// Store stages hold store files, not materialized source trees. Actual packed-store
// layouts need only a handful of levels. A fixed depth limit keeps descriptor
// use independent of untrusted input while one stream per level and one shared
// path keep both I/O and allocation linear on wide trees.
pub(crate) const MAX_STAGE_DIRECTORY_DEPTH: usize = 16;

pub(crate) fn check_stage_depth(depth: usize) -> io::Result<()> {
    if depth > MAX_STAGE_DIRECTORY_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "store directory exceeds depth limit of 16",
        ));
    }
    Ok(())
}

/// Visits files and directories in postorder using one open stream per level.
/// Only call on an isolated stage or on a store quiesced by the caller.
pub(crate) fn walk_stage(
    root: &Path,
    root_depth: usize,
    visit: impl FnMut(&Path, WalkEntry<'_>) -> io::Result<()>,
) -> io::Result<()> {
    check_stage_depth(root_depth)?;
    Directory::open(root)?.walk(root_depth, visit)
}

pub fn sync_directory(path: &Path) -> io::Result<()> {
    sync_directory_handle(&File::open(path)?)
}

/// Syncs directory entries through an already open directory handle.
/// macOS needs `fsync` here: Rust's `File::sync_all` can issue `F_FULLFSYNC`,
/// which is not supported on directory handles by all Apple filesystems.
pub fn sync_directory_handle(directory: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    return fsync(directory);
    #[cfg(not(target_os = "macos"))]
    {
        crate::publication_fault::before("durability.directory-sync")?;
        directory.sync_all()
    }
}

/// Request a device-cache flush after syncing namespace changes on this volume.
#[cfg(target_os = "macos")]
pub(crate) fn full_sync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    crate::publication_fault::before("durability.device-flush")?;

    loop {
        // SAFETY: the borrowed regular file holds the fd open across the syscall.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn fsync(file: impl std::os::fd::AsFd) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    crate::publication_fault::before("durability.fsync")?;

    loop {
        // SAFETY: the borrowed File holds the fd open across the syscall.
        if unsafe { libc::fsync(file.as_fd().as_raw_fd()) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn stage_walk_is_linear_and_syncs_directories_after_descendants() {
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage");
        let leaf = stage.join("deep/inside");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(temp.path().join("outside"), []).unwrap();
        fs::write(stage.join("root-file"), []).unwrap();
        const FILES: usize = 8_192;
        for i in 0..FILES {
            File::create_new(leaf.join(i.to_string())).unwrap();
        }

        let mut files = 0;
        let mut leaf_files = 0;
        let mut directories = Vec::<PathBuf>::new();
        walk_stage(&stage, 0, |relative, entry| {
            let path = stage.join(relative);
            let is_directory = matches!(entry, WalkEntry::Directory { .. });
            if is_directory {
                if path == leaf {
                    assert_eq!(leaf_files, FILES);
                }
                if path == stage {
                    assert_eq!(files, FILES + 1);
                }
                directories.push(path.to_path_buf());
            } else {
                files += 1;
                if path.parent() == Some(leaf.as_path()) {
                    leaf_files += 1;
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(directories, [leaf, stage.join("deep"), stage]);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn stage_walk_bounds_directory_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().canonicalize().unwrap().join("stage");
        let mut leaf = stage.clone();
        for _ in 0..MAX_STAGE_DIRECTORY_DEPTH {
            leaf.push("d");
        }
        fs::create_dir_all(&leaf).unwrap();
        let file = leaf.join("file");
        File::create_new(&file).unwrap();

        // Count only this stage's handles, even if unrelated descriptors are open.
        let mut saw_leaf_file = false;
        walk_stage(&stage, 0, |path, _| {
            if stage.join(path) == file {
                saw_leaf_file = true;
                let stage_descriptors = stage_descriptors(&stage)?;
                assert!(
                    (1..=MAX_STAGE_DIRECTORY_DEPTH + 2).contains(&stage_descriptors),
                    "{stage_descriptors} descriptors"
                );
            }
            Ok(())
        })
        .unwrap();
        assert!(saw_leaf_file);

        let too_deep = leaf.join("d");
        fs::create_dir(&too_deep).unwrap();
        let error = walk_stage(&stage, 0, |_, _| Ok(())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("depth limit of 16"), "{error}");
    }

    #[cfg(target_os = "linux")]
    fn stage_descriptors(stage: &Path) -> io::Result<usize> {
        Ok(fs::read_dir("/proc/self/fd")?
            .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
            .filter(|path| path.starts_with(stage))
            .count())
    }

    #[cfg(target_os = "macos")]
    fn stage_descriptors(stage: &Path) -> io::Result<usize> {
        use std::os::unix::ffi::OsStrExt;
        let mut count = 0;
        let mut path = [0_u8; libc::MAXPATHLEN as usize];
        for entry in fs::read_dir("/dev/fd")? {
            let fd: i32 = entry?
                .file_name()
                .to_string_lossy()
                .parse()
                .map_err(io::Error::other)?;
            // SAFETY: F_GETPATH writes at most MAXPATHLEN bytes into the supplied
            // buffer; the fd may close during enumeration, which is an error return.
            if unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } != -1 {
                let end = path
                    .iter()
                    .position(|&byte| byte == 0)
                    .expect("terminated path");
                if Path::new(std::ffi::OsStr::from_bytes(&path[..end])).starts_with(stage) {
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn checkout_staging_syncs_each_regular_leaf_and_directory_without_following_links() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let child = temp.path().join("child");
        fs::create_dir(&child).unwrap();
        const FILES: usize = 256;
        for i in 0..FILES {
            fs::write(child.join(i.to_string()), b"payload").unwrap();
        }
        symlink("not-present", child.join("link")).unwrap();
        let root = Directory::open(temp.path()).unwrap();
        let (synced, sites) =
            crate::publication_fault::capture(None, || sync_staged_checkout(root.file()));
        synced.unwrap();
        assert_eq!(sites.len(), FILES + 2);
        assert!(sites.iter().all(|site| *site == "durability.fsync"));
        assert_eq!(
            fs::read_link(child.join("link")).unwrap(),
            Path::new("not-present")
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn stage_walk_rejects_symlinks_and_special_files() {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage");
        fs::create_dir(&stage).unwrap();
        let bad = stage.join("link");
        symlink(temp.path(), &bad).unwrap();
        for root in [&stage, &bad] {
            let error = walk_stage(root, 0, |_, _| panic!("unexpected stage entry")).unwrap_err();
            assert!(matches!(
                error.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::NotADirectory
            ));
        }
        fs::remove_file(&bad).unwrap();
        let _socket = UnixListener::bind(stage.join("socket")).unwrap();
        let error = walk_stage(&stage, 0, |_, _| panic!("unexpected stage entry")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn syncs_a_closed_stage_and_its_publication_parents() {
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage/deep");
        fs::create_dir_all(&stage).unwrap();
        fs::write(stage.join("file"), b"contents").unwrap();
        sync_staged_directory(&temp.path().join("stage")).unwrap();
        sync_directory_handle(&File::open(temp.path()).unwrap()).unwrap();
    }
}
