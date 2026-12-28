//! Detecting whether a generation store lives on a local or network filesystem.
//!
//! Generation leases and garbage collection rely on directory `flock` (Unix)
//! or delete share modes (Windows), which behave unreliably on NFS, SMB, and
//! other remote mounts. This module rejects known network filesystems before
//! taking a lease or running `clean`.

use std::fs::File;
use std::io;

/// Whether a filesystem is safe to lock with `flock`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum FilesystemKind {
    /// A filesystem the store may lock.
    Local,

    /// A network filesystem, named by its type.
    Network(String),
}

/// Reports the filesystem that holds `file`.
///
/// Returns [`io::ErrorKind::Unsupported`] on a Unix that is neither Linux nor
/// macOS.
pub(super) fn classify(file: &File) -> io::Result<FilesystemKind> {
    platform::classify(file)
}

/// Whether a macOS `f_fstypename` names a network filesystem.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(super) fn is_network_type_name(name: &str) -> bool {
    matches!(name, "nfs" | "smbfs" | "afpfs" | "webdav" | "cifs" | "ftp")
}

/// The name of a Linux `f_type` magic number that is a network filesystem.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(super) fn network_magic_name(magic: u64) -> Option<&'static str> {
    match magic {
        0x0000_6969 => Some("nfs"),
        0x0000_517B => Some("smb"),
        0xFF53_4D42 => Some("cifs"),
        0xFE53_4D42 => Some("smb2"),
        0x7375_7245 => Some("coda"),
        0x5346_414F => Some("afs"),
        0x0000_564C => Some("ncpfs"),
        0x0102_1997 => Some("9p"),
        0x00C3_6400 => Some("ceph"),
        0x0116_1970 => Some("gfs2"),
        0x7461_636F => Some("ocfs2"),
        0xAAD7_AAEA => Some("panfs"),
        0x1983_0326 => Some("beegfs"),
        0x4750_4653 => Some("gpfs"),
        0x0BD0_0BD0 => Some("lustre"),
        _ => None,
    }
}

/// The filesystem kind of a drive type `GetDriveTypeW` reports.
#[cfg(windows)]
pub(super) fn drive_kind(drive_type: u32) -> FilesystemKind {
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

    if drive_type == DRIVE_REMOTE {
        FilesystemKind::Network("remote drive".to_owned())
    } else {
        FilesystemKind::Local
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::fs::File;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;

    use super::{FilesystemKind, is_network_type_name};

    pub(super) fn classify(file: &File) -> io::Result<FilesystemKind> {
        let mut stat = MaybeUninit::<libc::statfs>::uninit();

        // SAFETY: `file` is an open descriptor for the whole call, and `stat` is
        // writable storage of the size `fstatfs` fills.
        let result = unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) };

        if result != 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `fstatfs` returned 0, so it initialized every field of `stat`.
        let stat = unsafe { stat.assume_init() };
        let name = stat
            .f_fstypename
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| *byte as u8)
            .collect::<Vec<_>>();
        let name = String::from_utf8_lossy(&name).into_owned();

        Ok(if is_network_type_name(&name) {
            FilesystemKind::Network(name)
        } else {
            FilesystemKind::Local
        })
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs::File;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;

    use super::{FilesystemKind, network_magic_name};

    pub(super) fn classify(file: &File) -> io::Result<FilesystemKind> {
        let mut stat = MaybeUninit::<libc::statfs>::uninit();

        // SAFETY: `file` is an open descriptor for the whole call, and `stat` is
        // writable storage of the size `fstatfs` fills.
        let result = unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) };

        if result != 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `fstatfs` returned 0, so it initialized every field of `stat`.
        let stat = unsafe { stat.assume_init() };
        let magic = u64::from(stat.f_type as u32);

        Ok(match network_magic_name(magic) {
            Some(name) => FilesystemKind::Network(name.to_owned()),
            None => FilesystemKind::Local,
        })
    }
}

/// Resolves the handle's final path to its volume, so a `subst` drive of a
/// local directory classifies as the local volume it names.
#[cfg(windows)]
mod platform {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetDriveTypeW, GetFinalPathNameByHandleW, GetVolumePathNameW,
        VOLUME_NAME_DOS,
    };

    use super::{FilesystemKind, drive_kind};

    pub(super) fn classify(file: &File) -> io::Result<FilesystemKind> {
        let path = final_path(file)?;
        let mut volume = vec![0_u16; path.len() + 1];
        let capacity = u32::try_from(volume.len()).map_err(io::Error::other)?;

        // SAFETY: `path` is NUL-terminated, and `volume` is writable for
        // `capacity` UTF-16 units for the whole call.
        if unsafe { GetVolumePathNameW(path.as_ptr(), volume.as_mut_ptr(), capacity) } == 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `GetVolumePathNameW` succeeded, so `volume` holds a
        // NUL-terminated root path.
        let drive_type = unsafe { GetDriveTypeW(volume.as_ptr()) };

        Ok(drive_kind(drive_type))
    }

    /// The NUL-terminated path the handle names, with drive letters resolved.
    fn final_path(file: &File) -> io::Result<Vec<u16>> {
        let mut path = vec![0_u16; 512];

        loop {
            let capacity = u32::try_from(path.len()).map_err(io::Error::other)?;

            // SAFETY: the handle stays open for the call, and `path` is writable
            // for `capacity` UTF-16 units.
            let length = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    path.as_mut_ptr(),
                    capacity,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
                )
            } as usize;

            if length == 0 {
                return Err(io::Error::last_os_error());
            }

            if length < path.len() {
                path.truncate(length + 1);

                return Ok(path);
            }

            // A buffer that is too small gets the length with the NUL.
            path.resize(length, 0);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod platform {
    use std::fs::File;
    use std::io;

    use super::FilesystemKind;

    pub(super) fn classify(_file: &File) -> io::Result<FilesystemKind> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Ripht recognizes network filesystems only on macOS, Linux, and Windows",
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn macos_network_type_names_are_refused() {
        for name in ["nfs", "smbfs", "afpfs", "webdav", "cifs", "ftp"] {
            assert!(is_network_type_name(name), "{name}");
        }

        for name in ["apfs", "hfs", "msdos", "exfat", "devfs", "tmpfs", "", "NFS"] {
            assert!(!is_network_type_name(name), "{name}");
        }
    }

    #[test]
    fn linux_network_magic_numbers_are_refused() {
        assert_eq!(network_magic_name(0x6969), Some("nfs"));
        assert_eq!(network_magic_name(0x517B), Some("smb"));
        assert_eq!(network_magic_name(0xFF53_4D42), Some("cifs"));
        assert_eq!(network_magic_name(0xFE53_4D42), Some("smb2"));
        assert_eq!(network_magic_name(0x0102_1997), Some("9p"));
    }

    #[test]
    fn linux_local_magic_numbers_are_allowed() {
        for magic in [
            0xEF53_u64,  // ext2, ext3, ext4
            0x5846_5342, // xfs
            0x9123_683E, // btrfs
            0x0102_1994, // tmpfs
            0x794C_7630, // overlayfs
            0x6573_5546, // fuse: local or remote, and not classifiable
            0,
        ] {
            assert_eq!(network_magic_name(magic), None, "{magic:#x}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_remote_drive_is_refused_and_every_other_drive_type_is_local() {
        use windows_sys::Win32::System::WindowsProgramming::{
            DRIVE_CDROM, DRIVE_FIXED, DRIVE_NO_ROOT_DIR, DRIVE_RAMDISK, DRIVE_REMOTE,
            DRIVE_REMOVABLE, DRIVE_UNKNOWN,
        };

        assert_eq!(
            drive_kind(DRIVE_REMOTE),
            FilesystemKind::Network("remote drive".to_owned())
        );

        for drive_type in [
            DRIVE_UNKNOWN,
            DRIVE_NO_ROOT_DIR,
            DRIVE_REMOVABLE,
            DRIVE_FIXED,
            DRIVE_CDROM,
            DRIVE_RAMDISK,
        ] {
            assert_eq!(
                drive_kind(drive_type),
                FilesystemKind::Local,
                "{drive_type}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_temporary_directory_on_a_fixed_drive_is_local() {
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

        let directory = tempfile::tempdir().unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(directory.path())
            .unwrap();

        assert_eq!(classify(&file).unwrap(), FilesystemKind::Local);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_temporary_directory_is_local() {
        let directory = tempfile::tempdir().unwrap();
        let file = fs::File::open(directory.path()).unwrap();

        assert_eq!(classify(&file).unwrap(), FilesystemKind::Local);
    }
}
