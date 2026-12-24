//! The operating-system calls behind workspace files and transactions: opens that
//! never follow a symlink, calls relative to an open directory, and a few others.
//!
//! Unsupported targets cannot quietly fall back to path-based calls that race or
//! follow symlinks.

use std::{fs::File, io};

pub(crate) mod verified_path;

pub(crate) fn matches_file_identity(file: &File, expected: &std::fs::Metadata) -> io::Result<bool> {
    Ok(same_file(expected, &file.metadata()?))
}

pub(crate) fn same_file_handles(left: &File, right: &File) -> io::Result<bool> {
    matches_file_identity(left, &right.metadata()?)
}

/// Inode within the workspace volume. The publication barrier separately
/// checks live volume identity; device numbers need not survive a reboot.
pub(crate) fn inode_number(metadata: &std::fs::Metadata) -> io::Result<u64> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(metadata.ino())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = metadata;
        Err(io::ErrorKind::Unsupported.into())
    }
}

pub(crate) fn held_inode_number(file: &File) -> io::Result<u64> {
    inode_number(&file.metadata()?)
}

pub(crate) type FileIdentity = (u64, u64);

/// A named entry's identity and type from a single no-follow stat.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EntryIdentity {
    pub id: FileIdentity,
    pub kind: EntryKind,
    pub executable: bool,
    pub single_link: bool,
    pub owned: bool,
}

/// What a directory entry is, without following a symlink.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryKind {
    Directory,
    Regular,
    Symlink,
    Other,
}

/// Verified name policy on an open directory. Equal mount identities imply
/// the same volume-level name policy; Linux also has per-directory casefold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NamePolicy {
    pub(crate) mount: u64,
    pub(crate) lookup: NameLookup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NameLookup {
    ByteExact,
    #[cfg(target_os = "linux")]
    LinuxCasefold,
    #[cfg(target_os = "macos")]
    Apfs,
}

/// Whether an open may create the file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Creation {
    /// The file must exist.
    Existing,
    /// Create the file if it is missing.
    IfMissing,
    /// The file must not exist yet.
    New,
}

/// How to open a file. Opens never follow a symlink in the last component.
#[derive(Clone, Copy, Debug)]
pub struct OpenFile {
    pub read: bool,
    pub write: bool,
    pub append: bool,
    pub creation: Creation,
    /// Permission bits for a created file.
    pub mode: u32,
}

impl OpenFile {
    pub const READ: Self = Self {
        read: true,
        write: false,
        append: false,
        creation: Creation::Existing,
        mode: 0,
    };

    /// A private lock file, created if it is missing.
    pub const LOCK: Self = Self {
        read: true,
        write: true,
        append: false,
        creation: Creation::IfMissing,
        mode: 0o600,
    };
}

/// How a rename treats the destination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rename {
    /// Fail if the destination exists.
    NoReplace,
    /// Atomically replace the destination if it exists.
    Replace,
    /// Swap source and destination, both of which must exist.
    Exchange,
}

/// Whether the platform can flush all staged file data in a single batch.
pub const BATCH_STAGING_FLUSH: bool = cfg!(target_os = "linux");

/// Flushes directories on portable backends, or the entire staging batch on Linux.
pub fn sync_staged_batch(directory: &std::fs::File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return wheat_store::sync_filesystem(directory);
    #[cfg(not(target_os = "linux"))]
    sync_directory(directory)
}

pub use wheat_store::sync_directory_handle as sync_directory;

/// Flushes the device cache after directory metadata has been synced. `witness`
/// must be an open regular file on the same filesystem as the directory.
pub fn finish_directory_barrier(witness: &std::fs::File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    return posix::full_sync(witness);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = witness;
        Ok(())
    }
}

/// Whether `error` says a directory could not be removed because it has entries.
pub fn is_directory_not_empty(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use posix::*;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub use unsupported::*;

pub(crate) fn match_directory_name_policy(dir: &File, policy: NamePolicy) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if policy.lookup == NameLookup::LinuxCasefold {
        posix::enable_casefold_on_empty_directory(dir, policy)?;
    }
    if directory_name_policy(dir)? == policy {
        Ok(())
    } else {
        Err(unverified_name_policy())
    }
}

fn unverified_name_policy() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "workspace directory name policy cannot be verified",
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod posix {
    use std::{
        ffi::{CStr, CString, OsStr, OsString},
        fs::{File, Metadata, OpenOptions},
        io,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::{
                ffi::OsStrExt,
                fs::{MetadataExt, OpenOptionsExt},
            },
        },
        path::Path,
    };

    use super::{
        Creation, EntryIdentity, EntryKind, FileIdentity, NameLookup, NamePolicy, OpenFile, Rename,
        unverified_name_policy,
    };

    /// Bind mounts must not masquerade as a reachable workspace directory.
    pub(crate) fn workspace_mount(file: &File) -> io::Result<u64> {
        #[cfg(target_os = "linux")]
        return mount_id(file);
        #[cfg(target_os = "macos")]
        Ok(file.metadata()?.dev())
    }

    pub(crate) fn fd_length(file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.len())
    }

    pub(crate) fn directory_identity(directory: &File) -> io::Result<FileIdentity> {
        let metadata = directory.metadata()?;
        if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a directory",
            ));
        }
        Ok((metadata.dev(), metadata.ino()))
    }

    pub(crate) fn held_entry_identity(file: &File) -> io::Result<EntryIdentity> {
        let metadata = file.metadata()?;
        Ok(EntryIdentity {
            id: (metadata.dev(), metadata.ino()),
            kind: kind_from_mode(metadata.mode() as libc::mode_t),
            executable: metadata.mode() & 0o111 != 0,
            single_link: metadata.nlink() == 1,
            owned: metadata.uid() == unsafe { libc::geteuid() },
        })
    }

    pub(crate) fn named_entry_identity(
        directory: &File,
        name: &str,
    ) -> io::Result<Option<EntryIdentity>> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        match stat_probe_name(directory, &name) {
            Ok(stat) => Ok(Some(EntryIdentity {
                id: (stat.st_dev as _, stat.st_ino as _),
                kind: kind_from_mode(stat.st_mode),
                executable: stat.st_mode & 0o111 != 0,
                single_link: stat.st_nlink == 1,
                owned: stat.st_uid == unsafe { libc::geteuid() },
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn read_symlink_at(
        directory: &File,
        name: &str,
        out: &mut [u8],
    ) -> io::Result<usize> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        // SAFETY: the fd and name are live and the buffer contains out.len() writable bytes.
        let size = unsafe {
            libc::readlinkat(
                directory.as_raw_fd(),
                name.as_ptr(),
                out.as_mut_ptr().cast(),
                out.len(),
            )
        };
        usize::try_from(size).map_err(|_| io::Error::last_os_error())
    }

    /// Measure once at batch admission, when no phase-specific handles are open.
    pub(crate) fn available_descriptors() -> io::Result<usize> {
        let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        // SAFETY: getrlimit initializes the pointed-to structure on success.
        check(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) })?;
        let limit = unsafe { limit.assume_init() };
        #[cfg(target_os = "linux")]
        let fd_directory = "/proc/self/fd";
        #[cfg(target_os = "macos")]
        let fd_directory = "/dev/fd";
        let mut held = 0usize;
        // Count the enumeration's own fd too, leaving its permit as an extra margin.
        for entry in std::fs::read_dir(fd_directory)? {
            let _ = entry?;
            held += 1;
        }
        Ok(usize::try_from(limit.rlim_cur)
            .unwrap_or(usize::MAX)
            .saturating_sub(held))
    }

    #[cfg(target_os = "linux")]
    const FS_CASEFOLD_FL: libc::c_int = 0x4000_0000;
    #[cfg(target_os = "linux")]
    const FS_ENCRYPT_FL: libc::c_int = 0x0000_0800;
    /// Filesystem magics as the 32-bit numbers they are. libc's type for them, and for
    /// `statfs.f_type`, depends on the architecture and the C library.
    #[cfg(target_os = "linux")]
    mod magic {
        pub const BTRFS: u32 = libc::BTRFS_SUPER_MAGIC as u32;
        pub const EXT4: u32 = libc::EXT4_SUPER_MAGIC as u32;
        pub const F2FS: u32 = libc::F2FS_SUPER_MAGIC as u32;
        pub const OVERLAYFS: u32 = libc::OVERLAYFS_SUPER_MAGIC as u32;
        pub const TMPFS: u32 = libc::TMPFS_MAGIC as u32;
        // libc has no ramfs magic, and no XFS one for musl.
        pub const RAMFS: u32 = 0x8584_58f6;
        pub const XFS: u32 = 0x5846_5342;
    }

    /// `struct statx` from the UAPI linux/stat.h, with the fields read here named. libc
    /// has it for musl only behind an unstable cfg.
    #[cfg(target_os = "linux")]
    #[repr(C)]
    struct Statx {
        mask: u32,
        block_size: u32,
        before_mount_id: [u64; 17],
        mount_id: u64,
        rest: [u64; 13],
    }

    // The kernel writes 256 bytes whatever is asked for.
    #[cfg(target_os = "linux")]
    const _: () = {
        assert!(size_of::<Statx>() == 256);
        assert!(std::mem::offset_of!(Statx, mask) == 0);
        assert!(std::mem::offset_of!(Statx, mount_id) == 144);
    };

    #[cfg(target_os = "linux")]
    const STATX_MNT_ID: libc::c_uint = 0x1000;

    fn filesystem(dir: &File) -> io::Result<libc::statfs> {
        let mut fs = std::mem::MaybeUninit::uninit();
        // SAFETY: the fd is held by `dir` and the kernel writes one statfs.
        check(unsafe { libc::fstatfs(dir.as_raw_fd(), fs.as_mut_ptr()) })?;
        Ok(unsafe { fs.assume_init() })
    }

    #[cfg(target_os = "linux")]
    fn mount_id(dir: &File) -> io::Result<u64> {
        let mut stat = std::mem::MaybeUninit::<Statx>::zeroed();
        // st_dev alone does not distinguish a bind mount from its source.
        // SAFETY: fd and C string are valid; the kernel writes one statx.
        let result = unsafe {
            libc::syscall(
                libc::SYS_statx,
                dir.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                STATX_MNT_ID,
                stat.as_mut_ptr(),
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            // Before Linux 4.11 there is no statx, so no mount ID either.
            return Err(if error.raw_os_error() == Some(libc::ENOSYS) {
                unverified_name_policy()
            } else {
                error
            });
        }
        // SAFETY: zeroed bytes are a valid Statx, and the kernel only wrote integers.
        let stat = unsafe { stat.assume_init() };
        if stat.mask & STATX_MNT_ID == 0 {
            return Err(unverified_name_policy());
        }
        Ok(stat.mount_id)
    }

    #[cfg(target_os = "linux")]
    fn directory_flags(dir: &File) -> io::Result<libc::c_int> {
        // Despite the `long` encoded in this legacy ioctl number, the kernel
        // passes the flag word through `int __user *` (fs/ioctl.c).
        let mut flags: libc::c_int = 0;
        check(unsafe { libc::ioctl(dir.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) }).map_err(
            |error| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("cannot verify workspace directory flags: {error}"),
                )
            },
        )?;
        Ok(flags)
    }

    #[cfg(target_os = "linux")]
    fn xfs_has_ascii_ci(dir: &File) -> io::Result<bool> {
        // xfs_fsop_geom_v1 from the UAPI xfs_fs.h: flags at byte 92.
        // The ABI uses native endian fields. Zero initialization covers padding.
        #[repr(C)]
        struct Geometry {
            head: [u32; 8],
            counts: [u64; 4],
            uuid: [u8; 16],
            tail: [u32; 7],
        }
        let mut geometry: Geometry = unsafe { std::mem::zeroed() };
        let request = libc::_IOR::<Geometry>(b'X' as u32, 100);
        check(unsafe { libc::ioctl(dir.as_raw_fd(), request, &mut geometry) })?;
        Ok(geometry.tail[3] & (1 << 12) != 0) // XFS_FSOP_GEOM_FLAGS_DIRV2CI
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn directory_name_policy(dir: &File) -> io::Result<NamePolicy> {
        let fs = filesystem(dir)?;
        let filesystem = fs.f_type as u32;
        let lookup = match filesystem {
            magic::EXT4 | magic::F2FS | magic::TMPFS | magic::OVERLAYFS => {
                // Overlayfs (including kernels that support casefolded layers)
                // forwards GETFLAGS to the backing inode; casefolded layers must
                // agree on casefold status and encoding at mount and walk time.
                let flags = directory_flags(dir)?;
                if flags & FS_ENCRYPT_FL != 0 {
                    return Err(unverified_name_policy());
                }
                if flags & FS_CASEFOLD_FL != 0 {
                    // Do not model overlayfs: matching a backing-file flag and
                    // mount ID isn't enough to prove the real rename behavior.
                    if filesystem == magic::OVERLAYFS {
                        return Err(unverified_name_policy());
                    }
                    NameLookup::LinuxCasefold
                } else {
                    NameLookup::ByteExact
                }
            }
            magic::BTRFS | magic::RAMFS => NameLookup::ByteExact,
            magic::XFS if !xfs_has_ascii_ci(dir)? => NameLookup::ByteExact,
            _ => return Err(unverified_name_policy()),
        };
        Ok(NamePolicy {
            mount: mount_id(dir)?,
            lookup,
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn enable_casefold_on_empty_directory(
        dir: &File,
        policy: NamePolicy,
    ) -> io::Result<()> {
        let actual = directory_name_policy(dir)?;
        if actual.mount != policy.mount {
            return Err(unverified_name_policy());
        }
        if actual != policy {
            let flags = directory_flags(dir)? | FS_CASEFOLD_FL;
            check(unsafe { libc::ioctl(dir.as_raw_fd(), libc::FS_IOC_SETFLAGS, &flags) })?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn directory_name_policy(dir: &File) -> io::Result<NamePolicy> {
        let fs = filesystem(dir)?;
        // SAFETY: f_fstypename is a NUL-terminated string from fstatfs.
        if unsafe { CStr::from_ptr(fs.f_fstypename.as_ptr()) } != c"apfs" {
            return Err(unverified_name_policy());
        }
        // Darwin's fsid_t is two i32s, opaque in libc. APFS's case and
        // normalization policy is for the whole volume, not a directory bit.
        let mount =
            u64::from_ne_bytes(unsafe { std::mem::transmute::<libc::fsid_t, [u8; 8]>(fs.f_fsid) });
        Ok(NamePolicy {
            mount,
            lookup: NameLookup::Apfs,
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn same_open_mount(a: &File, b: &File) -> io::Result<bool> {
        Ok(mount_id(a)? == mount_id(b)?)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn same_open_mount(a: &File, b: &File) -> io::Result<bool> {
        Ok(directory_name_policy(a)?.mount == directory_name_policy(b)?.mount)
    }

    fn stat_probe_name(dir: &File, name: &CStr) -> io::Result<libc::stat> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        check(unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        Ok(unsafe { stat.assume_init() })
    }

    pub(crate) fn probe_file_number_at(dir: &File, name: &str) -> io::Result<u64> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        let stat = stat_probe_name(dir, &name)?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(io::Error::other(
                "workspace name marker was not a regular file",
            ));
        }
        Ok(stat.st_ino as _)
    }

    pub(crate) fn remove_probe_leaf(dir: &File, name: &str) -> io::Result<()> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        let stat = stat_probe_name(dir, &name)?;
        let leaf_type = stat.st_mode & libc::S_IFMT;
        if stat.st_uid != unsafe { libc::geteuid() }
            || stat.st_nlink != 1
            || !(leaf_type == libc::S_IFLNK || leaf_type == libc::S_IFREG && stat.st_size == 0)
        {
            return Err(io::Error::other(
                "refusing non-probe workspace name scratch entry",
            ));
        }
        check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) })
    }

    pub(crate) fn is_private_probe_directory(dir: &File) -> io::Result<bool> {
        let metadata = dir.metadata()?;
        Ok(metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o777 == 0o700)
    }

    pub(crate) fn set_probe_permissions(file: &File, mode: u32) -> io::Result<()> {
        check(unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) })
    }

    pub(crate) fn opened_file_number(file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.ino())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn full_sync(file: &File) -> io::Result<()> {
        loop {
            let result = check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) });
            if !matches!(&result, Err(error) if error.kind() == io::ErrorKind::Interrupted) {
                return result;
            }
        }
    }

    fn c_string(value: &[u8]) -> io::Result<CString> {
        CString::new(value)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains a NUL byte"))
    }

    // Supported local filesystems fit ordinary components in 255 bytes.
    // Keep probe and exact-hit loops allocation-free for those components;
    // still let the kernel report which longer names a volume accepts.
    fn component_c_string<'a>(
        value: &str,
        scratch: &'a mut [u8; 256],
    ) -> io::Result<std::borrow::Cow<'a, CStr>> {
        if value.len() < scratch.len() {
            scratch[..value.len()].copy_from_slice(value.as_bytes());
            scratch[value.len()] = 0;
            CStr::from_bytes_with_nul(&scratch[..=value.len()])
                .map(std::borrow::Cow::Borrowed)
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "name contains a NUL byte")
                })
        } else {
            c_string(value.as_bytes()).map(std::borrow::Cow::Owned)
        }
    }

    fn check(result: libc::c_int) -> io::Result<()> {
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn owned(fd: libc::c_int) -> io::Result<File> {
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    }

    pub fn open_directory(path: &Path) -> io::Result<File> {
        // A trailing slash or `/.` would make the last real name an
        // intermediate component, defeating the final-component no-follow.
        let mut name = path.as_os_str().as_encoded_bytes();
        while name.len() > 1 {
            if let Some(prefix) = name.strip_suffix(b"/") {
                name = prefix;
            } else if let Some(prefix) = name.strip_suffix(b"/.") {
                name = if prefix.is_empty() { b"/" } else { prefix };
            } else {
                break;
            }
        }
        let path = c_string(name)?;
        owned(unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })
    }

    pub fn open_directory_at(directory: &File, name: &str) -> io::Result<File> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        open_directory_component(directory, &name)
    }

    fn open_directory_component(directory: &File, name: &CStr) -> io::Result<File> {
        owned(unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })
    }

    pub(crate) fn make_owned_directory_at(
        directory: &File,
        name: &std::ffi::OsStr,
        mode: u32,
    ) -> io::Result<File> {
        let bytes = name.as_encoded_bytes();
        if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let name = c_string(bytes)?;
        check(unsafe {
            libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), mode as libc::mode_t)
        })?;
        // The destination parent is chosen by the caller and assumed to be
        // under cooperative control during mkdir/open. Never follow a link.
        open_directory_component(directory, &name)
    }

    /// Opens `name` in `directory`. A FIFO does not block the open.
    pub fn open_file_at(directory: &File, name: &str, how: OpenFile) -> io::Result<File> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        let access = match (how.read, how.write) {
            (_, false) => libc::O_RDONLY,
            (false, true) => libc::O_WRONLY,
            (true, true) => libc::O_RDWR,
        };
        let creation = match how.creation {
            Creation::Existing => 0,
            Creation::IfMissing => libc::O_CREAT,
            Creation::New => libc::O_CREAT | libc::O_EXCL,
        };
        let append = if how.append { libc::O_APPEND } else { 0 };
        owned(unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                access | creation | append | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                how.mode as libc::c_uint,
            )
        })
    }

    /// Opens the file at `path`, following symlinks in its parents but not in its
    /// last component.
    pub fn open_file(path: &Path, how: OpenFile) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options
            .read(how.read)
            .write(how.write)
            .append(how.append)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        match how.creation {
            Creation::Existing => {}
            Creation::IfMissing => {
                options.create(true).truncate(false).mode(how.mode);
            }
            Creation::New => {
                options.create_new(true).mode(how.mode);
            }
        }
        options.open(path)
    }

    pub fn make_directory_at(directory: &File, name: &str, mode: u32) -> io::Result<()> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        check(unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) })
    }

    pub fn symlink_at(target: &[u8], directory: &File, name: &str) -> io::Result<()> {
        let target = c_string(target)?;
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        check(unsafe { libc::symlinkat(target.as_ptr(), directory.as_raw_fd(), name.as_ptr()) })
    }

    pub fn remove_file_at(directory: &File, name: &str) -> io::Result<()> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        check(unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) })
    }

    pub fn remove_directory_at(directory: &File, name: &str) -> io::Result<()> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        check(unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) })
    }

    /// What `name` in `directory` is, or `None` if it does not exist.
    pub fn entry_kind_at(directory: &File, name: &str) -> io::Result<Option<EntryKind>> {
        Ok(entry_details_at(directory, name)?.map(|(kind, _)| kind))
    }

    pub(crate) fn entry_details_at(
        directory: &File,
        name: &str,
    ) -> io::Result<Option<(EntryKind, bool)>> {
        let mut scratch = [0; 256];
        let name = component_c_string(name, &mut scratch)?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        let result = unsafe {
            libc::fstatat(
                directory.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if let Err(error) = check(result) {
            return if error.kind() == io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(error)
            };
        }
        let mode = unsafe { stat.assume_init() }.st_mode;
        Ok(Some((kind_from_mode(mode), mode & 0o111 != 0)))
    }

    fn kind_from_mode(mode: libc::mode_t) -> EntryKind {
        match mode & libc::S_IFMT {
            libc::S_IFDIR => EntryKind::Directory,
            libc::S_IFREG => EntryKind::Regular,
            libc::S_IFLNK => EntryKind::Symlink,
            _ => EntryKind::Other,
        }
    }

    pub fn rename_at(
        source: &File,
        source_name: &str,
        destination: &File,
        destination_name: &str,
        how: Rename,
    ) -> io::Result<()> {
        let source_name = c_string(source_name.as_bytes())?;
        let destination_name = c_string(destination_name.as_bytes())?;
        if how == Rename::Replace {
            return check(unsafe {
                libc::renameat(
                    source.as_raw_fd(),
                    source_name.as_ptr(),
                    destination.as_raw_fd(),
                    destination_name.as_ptr(),
                )
            });
        }
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                source.as_raw_fd(),
                source_name.as_ptr(),
                destination.as_raw_fd(),
                destination_name.as_ptr(),
                match how {
                    Rename::NoReplace => libc::RENAME_NOREPLACE,
                    Rename::Exchange => libc::RENAME_EXCHANGE,
                    Rename::Replace => unreachable!(),
                },
            )
        };
        #[cfg(target_os = "macos")]
        let result = unsafe {
            libc::renameatx_np(
                source.as_raw_fd(),
                source_name.as_ptr(),
                destination.as_raw_fd(),
                destination_name.as_ptr(),
                match how {
                    Rename::NoReplace => libc::RENAME_EXCL,
                    Rename::Exchange => libc::RENAME_SWAP,
                    Rename::Replace => unreachable!(),
                },
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Enumerates the open directory, even after its name has changed.
    pub fn read_open_directory(
        directory: &File,
    ) -> io::Result<impl Iterator<Item = io::Result<OsString>>> {
        DirectoryNames::open(directory)
    }

    pub(crate) fn visit_open_directory(
        directory: &File,
        mut visit: impl FnMut(&OsStr) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut cursor = DirectoryNames::open(directory)?;
        while let Some(name) = cursor.next_name()? {
            visit(name)?;
        }
        Ok(())
    }

    /// Spends one unit of `remaining` per physical entry, even if the name
    /// cannot be represented or the entry disappeared after enumeration.
    /// Returns `false` on truncation, after at most one lookahead entry.
    /// Only filesystems without d_type need a descriptor-relative lookup.
    pub(crate) fn visit_workspace_directory(
        directory: &File,
        remaining: &mut usize,
        mut visit: impl FnMut(&str, bool),
    ) -> io::Result<bool> {
        let mut cursor = DirectoryNames::open(directory)?;
        while let Some((name, kind)) = cursor.next_entry()? {
            if *remaining == 0 {
                return Ok(false);
            }
            *remaining -= 1;
            let Some(name) = name.to_str() else { continue };
            let is_directory = match kind {
                libc::DT_DIR => true,
                libc::DT_UNKNOWN => match entry_kind_at(directory, name)? {
                    Some(kind) => kind == EntryKind::Directory,
                    None => continue, // Removed since enumeration.
                },
                _ => false,
            };
            visit(name, is_directory);
        }
        Ok(true)
    }

    #[cfg(test)]
    std::thread_local! {
        pub(crate) static DIRECTORY_ENTRY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    struct DirectoryNames(std::ptr::NonNull<libc::DIR>);

    impl DirectoryNames {
        fn open(directory: &File) -> io::Result<Self> {
            // Reopen `.` relative to the handle; dup would share the read offset.
            let file = open_directory_at(directory, ".")?;
            let cursor = unsafe { libc::fdopendir(file.as_raw_fd()) };
            let cursor = std::ptr::NonNull::new(cursor).ok_or_else(io::Error::last_os_error)?;
            // fdopendir takes ownership only on success.
            std::mem::forget(file);
            Ok(Self(cursor))
        }

        fn next_name(&mut self) -> io::Result<Option<&OsStr>> {
            Ok(self.next_entry()?.map(|(name, _)| name))
        }

        fn next_entry(&mut self) -> io::Result<Option<(&OsStr, u8)>> {
            loop {
                // At EOF readdir returns null without setting errno. An entry
                // is borrowed from the stream until the next call to readdir.
                #[cfg(target_os = "linux")]
                let errno = unsafe { libc::__errno_location() };
                #[cfg(target_os = "macos")]
                let errno = unsafe { libc::__error() };
                let entry = unsafe {
                    *errno = 0;
                    libc::readdir(self.0.as_ptr())
                };
                if entry.is_null() {
                    return if unsafe { *errno } == 0 {
                        Ok(None)
                    } else {
                        Err(io::Error::last_os_error())
                    };
                }
                let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
                if name != b"." && name != b".." {
                    #[cfg(test)]
                    DIRECTORY_ENTRY_READS.set(DIRECTORY_ENTRY_READS.get() + 1);
                    return Ok(Some((OsStr::from_bytes(name), unsafe { (*entry).d_type })));
                }
            }
        }
    }

    impl Drop for DirectoryNames {
        fn drop(&mut self) {
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    impl Iterator for DirectoryNames {
        type Item = io::Result<OsString>;

        fn next(&mut self) -> Option<Self::Item> {
            self.next_name()
                .map(|name| name.map(OsStr::to_owned))
                .transpose()
        }
    }

    /// Whether two opened files are the same file.
    pub fn same_file(a: &Metadata, b: &Metadata) -> bool {
        a.dev() == b.dev() && a.ino() == b.ino()
    }

    /// Bytes an unprivileged user may still write on the filesystem holding `path`.
    /// The product of two `u64` counts always fits a `u128`.
    pub fn available_bytes(path: &Path) -> io::Result<u128> {
        let path = c_string(path.as_os_str().as_encoded_bytes())?;
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `path` is a valid NUL-terminated C string and `stats` points to
        // writable storage.
        check(unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) })?;
        // SAFETY: a successful `statvfs` call initialized the output structure.
        let stats = unsafe { stats.assume_init() };
        Ok(u128::from(stats.f_bavail) * u128::from(stats.f_frsize))
    }

    /// Ends the process at once, without unwinding or running destructors.
    pub fn exit_immediately(code: i32) -> ! {
        unsafe { libc::_exit(code) }
    }

    /// Kills the process with SIGKILL, as a crash would.
    pub fn kill_self() -> ! {
        unsafe {
            libc::kill(libc::getpid(), libc::SIGKILL);
            libc::_exit(87)
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod unsupported {
    use super::{EntryIdentity, FileIdentity, NamePolicy, unverified_name_policy};
    use std::ffi::OsStr;

    pub(crate) fn workspace_mount(_: &File) -> io::Result<u64> {
        unsupported()
    }

    pub(crate) fn fd_length(_: &File) -> io::Result<u64> {
        unsupported()
    }

    pub(crate) fn directory_identity(_: &File) -> io::Result<FileIdentity> {
        unsupported()
    }

    pub(crate) fn named_entry_identity(_: &File, _: &str) -> io::Result<Option<EntryIdentity>> {
        unsupported()
    }

    pub(crate) fn held_entry_identity(_: &File) -> io::Result<EntryIdentity> {
        unsupported()
    }

    pub(crate) fn read_symlink_at(_: &File, _: &str, _: &mut [u8]) -> io::Result<usize> {
        unsupported()
    }

    pub(crate) fn available_descriptors() -> io::Result<usize> {
        unsupported()
    }

    pub(crate) fn directory_name_policy(_: &File) -> io::Result<NamePolicy> {
        Err(unverified_name_policy())
    }

    pub(crate) fn same_open_mount(_: &File, _: &File) -> io::Result<bool> {
        Err(unverified_name_policy())
    }

    pub(crate) fn remove_probe_leaf(_: &File, _: &str) -> io::Result<()> {
        Err(unverified_name_policy())
    }

    pub(crate) fn set_probe_permissions(_: &File, _: u32) -> io::Result<()> {
        Err(unverified_name_policy())
    }

    pub(crate) fn probe_file_number_at(_: &File, _: &str) -> io::Result<u64> {
        Err(unverified_name_policy())
    }

    pub(crate) fn opened_file_number(_: &File) -> io::Result<u64> {
        Err(unverified_name_policy())
    }

    pub(crate) fn entry_details_at(_: &File, _: &str) -> io::Result<Option<(EntryKind, bool)>> {
        Err(unverified_name_policy())
    }

    pub(crate) fn is_private_probe_directory(_: &File) -> io::Result<bool> {
        Err(unverified_name_policy())
    }

    pub(crate) fn visit_open_directory(
        _: &File,
        _: impl FnMut(&OsStr) -> io::Result<()>,
    ) -> io::Result<()> {
        Err(unverified_name_policy())
    }

    use std::{
        ffi::OsString,
        fs::{File, Metadata},
        io,
        path::Path,
    };

    use super::{EntryKind, OpenFile, Rename};

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Wheat's workspace file operations need Linux or macOS",
        ))
    }

    pub fn open_directory(_path: &Path) -> io::Result<File> {
        unsupported()
    }

    pub fn open_directory_at(_directory: &File, _name: &str) -> io::Result<File> {
        unsupported()
    }

    pub fn open_file_at(_directory: &File, _name: &str, _how: OpenFile) -> io::Result<File> {
        unsupported()
    }

    pub fn open_file(_path: &Path, _how: OpenFile) -> io::Result<File> {
        unsupported()
    }

    pub fn make_directory_at(_directory: &File, _name: &str, _mode: u32) -> io::Result<()> {
        unsupported()
    }

    pub(crate) fn make_owned_directory_at(
        _: &File,
        _: &std::ffi::OsStr,
        _: u32,
    ) -> io::Result<File> {
        unsupported()
    }

    pub fn symlink_at(_target: &[u8], _directory: &File, _name: &str) -> io::Result<()> {
        unsupported()
    }

    pub fn remove_file_at(_directory: &File, _name: &str) -> io::Result<()> {
        unsupported()
    }

    pub fn remove_directory_at(_directory: &File, _name: &str) -> io::Result<()> {
        unsupported()
    }

    pub fn entry_kind_at(_directory: &File, _name: &str) -> io::Result<Option<EntryKind>> {
        unsupported()
    }

    pub fn rename_at(
        _source: &File,
        _source_name: &str,
        _destination: &File,
        _destination_name: &str,
        _how: Rename,
    ) -> io::Result<()> {
        unsupported()
    }

    pub(crate) fn visit_workspace_directory(
        _directory: &File,
        _remaining: &mut usize,
        _visit: impl FnMut(&str, bool),
    ) -> io::Result<bool> {
        unsupported()
    }

    pub fn read_open_directory(
        _directory: &File,
    ) -> io::Result<std::iter::Empty<io::Result<OsString>>> {
        unsupported()
    }

    /// Without a file identity to compare, no two files count as the same.
    pub fn same_file(_a: &Metadata, _b: &Metadata) -> bool {
        false
    }

    pub fn available_bytes(_path: &Path) -> io::Result<u128> {
        unsupported()
    }

    pub fn exit_immediately(code: i32) -> ! {
        std::process::exit(code)
    }

    pub fn kill_self() -> ! {
        std::process::abort()
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use super::*;

    /// The kernel's own account of the open directory's mount, next to `statx`'s.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_is_on_the_mount_the_kernel_lists_for_its_descriptor() {
        use std::os::fd::AsRawFd;

        let root = tempfile::tempdir().unwrap();
        let directory = open_directory(root.path()).unwrap();
        let info =
            fs::read_to_string(format!("/proc/self/fdinfo/{}", directory.as_raw_fd())).unwrap();
        let listed = info
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap();

        assert_eq!(directory_name_policy(&directory).unwrap().mount, listed);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn new_file(mode: u32) -> OpenFile {
        OpenFile {
            read: false,
            write: true,
            append: false,
            creation: Creation::New,
            mode,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn entries_are_described_without_following_symlinks() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("directory")).unwrap();
        fs::write(root.path().join("file"), b"bytes").unwrap();
        symlink("directory", root.path().join("link")).unwrap();
        let directory = open_directory(root.path()).unwrap();

        assert_eq!(
            entry_kind_at(&directory, "directory").unwrap(),
            Some(EntryKind::Directory)
        );
        assert_eq!(
            entry_kind_at(&directory, "file").unwrap(),
            Some(EntryKind::Regular)
        );
        assert_eq!(
            entry_kind_at(&directory, "link").unwrap(),
            Some(EntryKind::Symlink)
        );
        assert_eq!(entry_kind_at(&directory, "missing").unwrap(), None);

        let mut names = read_open_directory(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["directory", "file", "link"]);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn directory_read_survives_rename_and_has_independent_cursors() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join("old");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("original"), b"").unwrap();
        let dir = open_directory(&old).unwrap();
        fs::rename(&old, temp.path().join("moved")).unwrap();
        fs::create_dir(&old).unwrap();
        fs::write(old.join("replacement"), b"").unwrap();

        let mut first = read_open_directory(&dir).unwrap();
        assert_eq!(first.next().unwrap().unwrap(), "original");
        let mut second = read_open_directory(&dir).unwrap();
        assert_eq!(second.next().unwrap().unwrap(), "original");
        assert!(first.next().is_none());
        assert!(second.next().is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn opens_refuse_a_symlink_in_the_last_component() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("directory")).unwrap();
        fs::write(root.path().join("file"), b"bytes").unwrap();
        symlink("file", root.path().join("file-link")).unwrap();
        symlink("directory", root.path().join("directory-link")).unwrap();
        let directory = open_directory(root.path()).unwrap();

        open_file_at(&directory, "file", OpenFile::READ).unwrap();
        open_file(&root.path().join("file"), OpenFile::READ).unwrap();
        open_directory_at(&directory, "directory").unwrap();
        assert!(open_file_at(&directory, "file-link", OpenFile::READ).is_err());
        assert!(open_file(&root.path().join("file-link"), OpenFile::READ).is_err());
        assert!(open_file(&root.path().join("file-link"), OpenFile::LOCK).is_err());
        assert!(open_directory_at(&directory, "directory-link").is_err());
        for spelling in ["directory-link", "directory-link/", "directory-link/./."] {
            assert!(
                open_directory(&root.path().join(spelling)).is_err(),
                "{spelling}"
            );
        }
        open_directory(&root.path().join("directory/./")).unwrap();
        // A lock file is created once and then reopened, never truncated.
        open_file(&root.path().join("lock"), OpenFile::LOCK).unwrap();
        fs::write(root.path().join("lock"), b"kept").unwrap();
        open_file(&root.path().join("lock"), OpenFile::LOCK).unwrap();
        assert_eq!(fs::read(root.path().join("lock")).unwrap(), b"kept");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn created_files_and_directories_take_the_requested_mode() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let directory = open_directory(root.path()).unwrap();
        let file = open_file_at(&directory, "private", new_file(0o600)).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let script = open_file_at(&directory, "script", new_file(0o700)).unwrap();
        assert_eq!(
            script.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let error = open_file_at(&directory, "private", new_file(0o600)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);

        make_directory_at(&directory, "made", 0o700).unwrap();
        let made = fs::metadata(root.path().join("made")).unwrap();
        assert_eq!(made.permissions().mode() & 0o777, 0o700);
        symlink_at(b"made", &directory, "made-link").unwrap();
        assert_eq!(
            fs::read_link(root.path().join("made-link")).unwrap(),
            std::path::Path::new("made")
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn renames_keep_or_swap_the_destination() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a"), b"a").unwrap();
        fs::write(root.path().join("b"), b"b").unwrap();
        let directory = open_directory(root.path()).unwrap();

        let error = rename_at(&directory, "a", &directory, "b", Rename::NoReplace).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        rename_at(&directory, "a", &directory, "b", Rename::Exchange).unwrap();
        assert_eq!(fs::read(root.path().join("a")).unwrap(), b"b");
        assert_eq!(fs::read(root.path().join("b")).unwrap(), b"a");
        rename_at(&directory, "a", &directory, "c", Rename::NoReplace).unwrap();
        assert!(!root.path().join("a").exists());
        assert_eq!(fs::read(root.path().join("c")).unwrap(), b"b");
        rename_at(&directory, "b", &directory, "c", Rename::Replace).unwrap();
        assert!(!root.path().join("b").exists());
        assert_eq!(fs::read(root.path().join("c")).unwrap(), b"a");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn removal_tells_a_nonempty_directory_apart() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("full/inner")).unwrap();
        fs::create_dir(root.path().join("empty")).unwrap();
        fs::write(root.path().join("file"), b"bytes").unwrap();
        let directory = open_directory(root.path()).unwrap();

        let error = remove_directory_at(&directory, "full").unwrap_err();
        assert!(is_directory_not_empty(&error), "{error:?}");
        remove_directory_at(&directory, "empty").unwrap();
        remove_file_at(&directory, "file").unwrap();
        let error = remove_file_at(&directory, "file").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!is_directory_not_empty(&error));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn identity_and_free_space_come_from_the_filesystem() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a"), b"a").unwrap();
        fs::write(root.path().join("b"), b"b").unwrap();
        let a = File::open(root.path().join("a"))
            .unwrap()
            .metadata()
            .unwrap();
        let again = fs::metadata(root.path().join("a")).unwrap();
        let b = fs::metadata(root.path().join("b")).unwrap();
        assert!(same_file(&a, &again));
        assert!(!same_file(&a, &b));
        assert!(available_bytes(root.path()).unwrap() > 0);
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn every_call_is_refused_on_unsupported_targets() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("file"), b"bytes").unwrap();
        let file = File::open(root.path().join("file")).unwrap();
        let refused = |error: io::Error| error.kind() == io::ErrorKind::Unsupported;

        assert!(refused(open_directory(root.path()).unwrap_err()));
        assert!(refused(
            open_file(&root.path().join("file"), OpenFile::READ).unwrap_err()
        ));
        assert!(refused(
            open_file_at(&file, "file", OpenFile::READ).unwrap_err()
        ));
        assert!(refused(entry_kind_at(&file, "file").unwrap_err()));
        assert!(refused(remove_file_at(&file, "file").unwrap_err()));
        assert!(refused(
            rename_at(&file, "a", &file, "b", Rename::NoReplace).unwrap_err()
        ));
        assert!(refused(read_open_directory(&file).unwrap_err()));
        assert!(refused(available_bytes(root.path()).unwrap_err()));
        let metadata = file.metadata().unwrap();
        assert!(!same_file(&metadata, &metadata));
    }
}
