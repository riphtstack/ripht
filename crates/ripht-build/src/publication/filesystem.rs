//! Classifies the filesystem under a generation directory.
//!
//! `flock` on a directory is dependable on local filesystems. On network
//! filesystems its behavior depends on the server and the client, so leases and
//! collection refuse them.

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

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    use std::fs::File;
    use std::io;

    use super::FilesystemKind;

    pub(super) fn classify(_file: &File) -> io::Result<FilesystemKind> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "filesystem classification requires Linux or macOS",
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

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_temporary_directory_is_local() {
        let directory = tempfile::tempdir().unwrap();
        let file = fs::File::open(directory.path()).unwrap();

        assert_eq!(classify(&file).unwrap(), FilesystemKind::Local);
    }
}
