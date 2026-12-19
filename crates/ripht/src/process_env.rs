//! Changing the process environment.
//!
//! `std::env::remove_var`, or replacing `environ`, is sound only while no other
//! thread reads or writes the environment, which no caller can promise once a
//! library may have spawned one. So a change first counts the process's threads
//! and refuses unless there is exactly one. Windows serializes environment
//! access itself, and the standard library documents removal there as always
//! safe.

use std::error::Error;
use std::fmt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::{Duration, Instant};

/// The process environment was left unchanged.
#[derive(Debug)]
#[cfg_attr(
    windows,
    expect(
        dead_code,
        reason = "Windows serializes environment access, so it never refuses"
    )
)]
pub(crate) enum OtherThreads {
    /// This many threads ran.
    Running(usize),
    /// The process's thread count could not be read.
    Unknown,
}

impl fmt::Display for OtherThreads {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running(threads) => write!(
                formatter,
                "the process environment was left unchanged: {threads} threads run, so this must run before any thread is spawned"
            ),
            Self::Unknown => write!(
                formatter,
                "the process environment was left unchanged: the process's thread count could not be read"
            ),
        }
    }
}

impl Error for OtherThreads {}

/// Removes every name in `names` from the process environment, when this
/// process runs only the calling thread.
pub(crate) fn remove_while_single_threaded(names: &[&str]) -> Result<(), OtherThreads> {
    while_single_threaded(|| {
        for name in names {
            // SAFETY: the process runs this one thread, or the platform
            // serializes environment access (Windows).
            unsafe { std::env::remove_var(name) };
        }
    })
}

/// Runs `change` when this process runs only the calling thread.
pub(crate) fn while_single_threaded<T>(change: impl FnOnce() -> T) -> Result<T, OtherThreads> {
    single_threaded()?;
    Ok(change())
}

#[cfg(windows)]
fn single_threaded() -> Result<(), OtherThreads> {
    Ok(())
}

/// A joined thread is still counted until the kernel releases it, which can
/// trail the join: macOS reaps it later, and Linux wakes the joiner before the
/// exiting thread leaves `/proc/self/stat`. A count above one is read again
/// for a short while before it refuses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn single_threaded() -> Result<(), OtherThreads> {
    const SETTLE: Duration = Duration::from_millis(100);

    let started = Instant::now();
    loop {
        match thread_count() {
            Some(threads) if threads > 1 && started.elapsed() < SETTLE => {
                std::thread::sleep(Duration::from_millis(1));
            }
            threads => return single(threads),
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn single_threaded() -> Result<(), OtherThreads> {
    Err(OtherThreads::Unknown)
}

#[cfg(not(windows))]
fn single(threads: Option<usize>) -> Result<(), OtherThreads> {
    match threads {
        Some(1) => Ok(()),
        Some(threads) => Err(OtherThreads::Running(threads)),
        None => Err(OtherThreads::Unknown),
    }
}

/// `num_threads`, field 20 of `/proc/[pid]/stat` (proc(5)). Fields are counted
/// after the command name, which is parenthesized and may hold spaces, `)`, or
/// bytes that are not UTF-8.
#[cfg(any(target_os = "linux", test))]
fn stat_thread_count(stat: &[u8]) -> Option<usize> {
    let close = stat.iter().rposition(|&byte| byte == b')')?;
    let fields = std::str::from_utf8(&stat[close + 1..]).ok()?;
    fields.split_ascii_whitespace().nth(17)?.parse().ok()
}

#[cfg(target_os = "linux")]
fn thread_count() -> Option<usize> {
    std::fs::read("/proc/self/stat")
        .ok()
        .and_then(|stat| stat_thread_count(&stat))
}

#[cfg(target_os = "macos")]
fn thread_count() -> Option<usize> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `info` is a writable `proc_taskinfo`, the buffer `PROC_PIDTASKINFO`
    // fills, and `size` is its length.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the call filled all `size` bytes.
    let info = unsafe { info.assume_init() };
    usize::try_from(info.pti_threadnum).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stat line whose fields after the name start with `S` (state) and whose
    /// twentieth field is `threads`.
    fn stat(name: &[u8], threads: &str) -> Vec<u8> {
        let mut line = b"4242 (".to_vec();
        line.extend_from_slice(name);
        line.extend_from_slice(b") S");
        for field in 4..20 {
            line.extend_from_slice(format!(" {field}").as_bytes());
        }
        line.extend_from_slice(format!(" {threads} 0 1234\n").as_bytes());
        line
    }

    #[test]
    fn the_thread_count_is_field_twenty_whatever_the_command_name_holds() {
        assert_eq!(stat_thread_count(&stat(b"ripht", "1")), Some(1));
        assert_eq!(stat_thread_count(&stat(b"a) b (c", "7")), Some(7));
        assert_eq!(stat_thread_count(&stat(b"\xc3\xa9\xc3", "3")), Some(3));
    }

    #[test]
    fn a_stat_line_without_the_field_has_no_count() {
        assert_eq!(stat_thread_count(b"4242 (ripht) S 1 2"), None);
        assert_eq!(stat_thread_count(b"no name at all"), None);
        assert_eq!(stat_thread_count(&stat(b"ripht", "x")), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn only_one_thread_allows_removal() {
        assert!(single(Some(1)).is_ok());
        assert!(matches!(single(Some(2)), Err(OtherThreads::Running(2))));
        assert!(matches!(single(None), Err(OtherThreads::Unknown)));
    }
}
