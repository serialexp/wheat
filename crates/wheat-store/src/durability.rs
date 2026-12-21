use std::{
    fs::{self, File},
    io,
    path::Path,
};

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
    pub(crate) fn sync_file(self, file: &File) -> io::Result<()> {
        match self {
            Self::Durable => file.sync_all(),
            Self::Deferred => Ok(()),
        }
    }

    pub(crate) fn sync_directory(self, path: &Path) -> io::Result<()> {
        match self {
            Self::Durable => sync_directory(path),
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
/// The macOS walker allows up to 64 nested directories below the stage root.
#[cfg(target_os = "linux")]
pub fn sync_staged_directory(path: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let file = File::open(path)?;
    let result = unsafe { libc::syncfs(file.as_raw_fd()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
pub fn sync_staged_directory(path: &Path) -> io::Result<()> {
    // fsync every vnode, then request a device-cache flush once, not once per
    // file. Any regular file on the stage's filesystem can issue that flush.
    let mut flush = None;
    walk_stage(path, |path, is_directory| {
        let file = File::open(path)?;
        fsync(&file)?;
        if !is_directory && flush.is_none() {
            flush = Some(file);
        }
        Ok(())
    })?;
    match flush {
        Some(file) => file.sync_all(),
        None => Ok(()), // No regular file from which to request a device flush.
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn sync_staged_directory(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "syncing a staged directory is supported on Linux and macOS",
    ))
}

// A stage holds store files, not materialized source trees. Keep the maximum
// far below macOS's default 256 descriptors, with room for the caller's handles.
#[cfg(any(target_os = "macos", test))]
const MAX_STAGE_DIRECTORY_DEPTH: usize = 64;

/// Walk one directory stream per level, reusing a single path buffer. `visit`
/// sees each regular file and each directory exactly once, in postorder.
#[cfg(any(target_os = "macos", test))]
fn walk_stage(root: &Path, mut visit: impl FnMut(&Path, bool) -> io::Result<()>) -> io::Result<()> {
    if !fs::symlink_metadata(root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "stage root must be a directory, not a symlink or file",
        ));
    }
    let mut path = root.to_path_buf();
    let mut directories = vec![fs::read_dir(root)?];
    while let Some(directory) = directories.last_mut() {
        if let Some(entry) = directory.next() {
            let entry = entry?;
            let kind = entry.file_type()?;
            path.push(entry.file_name());
            if kind.is_dir() {
                // The existing stream count is the child directory's depth.
                if directories.len() > MAX_STAGE_DIRECTORY_DEPTH {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "stage directory exceeds depth limit of {MAX_STAGE_DIRECTORY_DEPTH}: {}",
                            path.display()
                        ),
                    ));
                }
                directories.push(fs::read_dir(&path)?);
            } else if kind.is_file() {
                visit(&path, false)?;
                path.pop();
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "stage entry must be a regular file or directory: {}",
                        path.display()
                    ),
                ));
            }
        } else {
            directories.pop();
            visit(&path, true)?;
            path.pop();
        }
    }
    Ok(())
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
    directory.sync_all()
}

#[cfg(target_os = "macos")]
fn fsync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    loop {
        // SAFETY: the borrowed File holds the fd open across the syscall.
        if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Creates missing ancestors of a publication directory, syncing each new
/// directory entry in its parent. Already provisioned ancestors are reused.
pub(crate) fn create_dir_all_durable(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let parent = path.parent().ok_or(io::ErrorKind::NotFound)?;
    create_dir_all_durable(parent)?;
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(error) => return Err(error),
    }
    sync_directory(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
        walk_stage(&stage, |path, is_directory| {
            assert!(path.starts_with(&stage));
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

    #[cfg(target_os = "linux")]
    #[test]
    fn stage_walk_bounds_directory_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage");
        let mut leaf = stage.clone();
        for _ in 0..64 {
            leaf.push("d");
        }
        fs::create_dir_all(&leaf).unwrap();
        let file = leaf.join("file");
        File::create_new(&file).unwrap();

        // Count only this stage's handles, even if unrelated descriptors are open.
        let mut saw_leaf_file = false;
        walk_stage(&stage, |path, _| {
            if path == file {
                saw_leaf_file = true;
                let stage_descriptors = fs::read_dir("/proc/self/fd")?
                    .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
                    .filter(|path| path.starts_with(&stage))
                    .count();
                assert!(stage_descriptors <= 65, "{stage_descriptors} descriptors");
            }
            Ok(())
        })
        .unwrap();
        assert!(saw_leaf_file);

        let too_deep = leaf.join("d");
        fs::create_dir(&too_deep).unwrap();
        let error = walk_stage(&stage, |_, _| Ok(())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("depth limit of 64"), "{error}");
        assert!(
            error.to_string().contains(too_deep.to_str().unwrap()),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stage_walk_rejects_symlinks_and_special_files() {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage");
        fs::create_dir(&stage).unwrap();
        let bad = stage.join("link");
        symlink(temp.path(), &bad).unwrap();
        for root in [&stage, &bad] {
            let error = walk_stage(root, |_, _| panic!("unexpected stage entry")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
        fs::remove_file(&bad).unwrap();
        let _socket = UnixListener::bind(stage.join("socket")).unwrap();
        let error = walk_stage(&stage, |_, _| panic!("unexpected stage entry")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn syncs_a_closed_stage_and_its_publication_parents() {
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage/deep");
        create_dir_all_durable(&stage).unwrap();
        fs::write(stage.join("file"), b"contents").unwrap();
        sync_staged_directory(&temp.path().join("stage")).unwrap();
        sync_directory_handle(&File::open(temp.path()).unwrap()).unwrap();
    }
}
