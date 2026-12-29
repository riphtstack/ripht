//! Unlinked local-file lock used by recoverable wake channels so only one
//! child process can hold a receiver at a time, while allowing a replacement
//! child to claim it once the previous holder exits.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, fcntl};

use super::{CapabilityError, Reason};

pub(super) struct Lease(File);

fn unavailable(message: &'static str) -> CapabilityError {
    CapabilityError::new(Reason::LeaseUnavailable, message)
}

impl Lease {
    pub(super) fn create() -> Result<Self, CapabilityError> {
        let temporary = tempfile::NamedTempFile::new_in(std::env::temp_dir())
            .map_err(|_| unavailable("could not create receiver lease file"))?;
        let (file, path) = temporary.into_parts();
        // The anonymous tempfile fallback ignores unlink errors. Explicit removal is
        // required here: no other library may reopen this inode and release our lock.
        path.close()
            .map_err(|_| unavailable("could not unlink receiver lease file"))?;
        if file
            .metadata()
            .map_err(|_| unavailable("could not inspect receiver lease file"))?
            .nlink()
            != 0
        {
            return Err(unavailable(
                "receiver lease file still has a directory link",
            ));
        }
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: `file` owns the descriptor and `stat` provides correctly sized writable
        // storage. Successful fstatfs initializes every field read below.
        if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } == -1 {
            return Err(unavailable("could not inspect receiver lease filesystem"));
        }
        // SAFETY: fstatfs succeeded above.
        let stat = unsafe { stat.assume_init() };
        #[cfg(target_os = "macos")]
        let supported = stat.f_flags & libc::MNT_LOCAL as u32 != 0;
        #[cfg(target_os = "linux")]
        #[allow(clippy::unnecessary_cast)]
        // f_type is unsigned on musl and signed on glibc.
        let supported = supported_linux_filesystem(stat.f_type as u64);
        if !supported {
            return Err(unavailable(
                "receiver lease requires a supported local filesystem",
            ));
        }
        Ok(Self(file))
    }

    pub(super) fn acquire(&self) -> Result<(), CapabilityError> {
        let lock = libc::flock {
            l_type: libc::F_WRLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: 0,
            l_len: 1,
            l_pid: 0,
        };
        fcntl(&self.0, FcntlArg::F_SETLK(&lock))
            .map(|_| ())
            .map_err(|error| match error {
                Errno::EACCES | Errno::EAGAIN => CapabilityError::new(
                    Reason::ReceiverInUse,
                    "another process owns the receiver lease",
                ),
                Errno::EINTR => CapabilityError::new(
                    Reason::ClaimInterrupted,
                    "receiver lease acquisition was interrupted",
                ),
                _ => unavailable("receiver lease acquisition failed"),
            })
    }
}

// Constants from Linux uapi/linux/magic.h; libc does not expose XFS on musl.
#[cfg(any(target_os = "linux", test))]
fn supported_linux_filesystem(kind: u64) -> bool {
    matches!(
        kind,
        0x0102_1994 | 0xef53 | 0x5846_5342 | 0x9123_683e | 0x794c_7630
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_and_unknown_filesystems_cannot_back_a_lease() {
        for kind in [0x6969, 0xff53_4d42, 0x6573_5546, 0] {
            assert!(!supported_linux_filesystem(kind));
        }
        for kind in [0x0102_1994, 0xef53, 0x5846_5342, 0x9123_683e, 0x794c_7630] {
            assert!(supported_linux_filesystem(kind));
        }
    }

    #[test]
    fn lease_is_an_unlinked_close_on_exec_file() {
        let lease = Lease::create().unwrap();
        assert_eq!(lease.0.metadata().unwrap().nlink(), 0);
        assert_ne!(
            fcntl(&lease.0, FcntlArg::F_GETFD).unwrap() & libc::FD_CLOEXEC,
            0
        );
    }
}
