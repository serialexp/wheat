//! Checked pathname bridge for dependencies without a descriptor API. A
//! pathname is not a capability; each caller documents its remaining race
//! assumptions and what it verifies before and after opening.

use std::{fs::File, io, path::PathBuf};

#[cfg(target_os = "linux")]
fn directory_path(directory: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd as _;
    std::fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))
}

#[cfg(target_os = "macos")]
fn directory_path(directory: &File) -> io::Result<PathBuf> {
    use std::{
        ffi::{CStr, OsStr},
        os::{fd::AsRawFd as _, unix::ffi::OsStrExt as _},
    };
    let mut path = [0; libc::PATH_MAX as usize];
    if unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let path = CStr::from_bytes_until_nul(&path).map_err(io::Error::other)?;
    Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn directory_path(_: &File) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no verified directory pathname",
    ))
}

pub(crate) fn verified_directory(directory: &File) -> io::Result<PathBuf> {
    let path = directory_path(directory)?;
    verify_directory(directory, &path)?;
    Ok(path)
}

pub(crate) fn verify_directory(directory: &File, path: &std::path::Path) -> io::Result<()> {
    // Verify that the final directory still names the held object. Only the
    // dependency can specify whether it follows ancestors on its own open.
    let current = super::open_directory(path)?;
    if !super::same_file(&current.metadata()?, &directory.metadata()?) {
        return Err(io::Error::other(
            "path no longer names the opened directory",
        ));
    }
    Ok(())
}

pub(crate) fn single_link(file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let info = file.metadata()?;
        Ok(info.is_file() && info.nlink() == 1)
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(false)
    }
}

/// Validate an optional private leaf without opening the inode. Closing an
/// extra descriptor to a SQLite file can release this process's POSIX locks.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn absent_or_single_link_regular(directory: &File, name: &str) -> io::Result<bool> {
    use std::{ffi::CString, mem::MaybeUninit, os::fd::AsRawFd as _};

    if matches!(name, "" | "." | "..") || name.contains('/') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = CString::new(name)?;
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: name is a valid single component, and stat is writable for fstatat.
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(true)
        } else {
            Err(error)
        };
    }
    let stat = unsafe { stat.assume_init() };
    Ok(stat.st_mode & libc::S_IFMT == libc::S_IFREG && stat.st_nlink == 1)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn absent_or_single_link_regular(_: &File, _: &str) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}
