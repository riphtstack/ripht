//! Single-threaded guards for mutating the process environment.
//!
//! Calling `std::env::remove_var` or replacing `environ` on Unix is only sound
//! when no other thread is reading or writing the environment. Before mutating
//! the environment on macOS or Linux, this module queries the OS thread count
//! and refuses if more than one thread is running. Windows serializes
//! environment access internally, so mutations are always permitted there.

use std::error::Error;
#[cfg(any(feature = "serve", feature = "native"))]
use std::ffi::OsStr;
use std::fmt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::{Duration, Instant};

/// Error returned when the process environment cannot be safely mutated.
#[derive(Debug)]
#[cfg_attr(
    windows,
    expect(
        dead_code,
        reason = "Windows serializes environment access, so it never refuses"
    )
)]
pub(crate) enum OtherThreads {
    /// More than one OS thread is currently active in the process.
    Running(usize),
    /// The OS thread count could not be determined.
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

/// `1` in a PHP child. The child removes it before its PHP starts.
#[cfg(any(feature = "serve", feature = "native"))]
pub(crate) const CHILD_PROCESS_ENV: &str = "RIPHT_CHILD_PROCESS";

/// Whether `ripht_process_run` started this process.
#[cfg(any(feature = "serve", feature = "native"))]
pub(crate) fn is_php_child() -> bool {
    std::env::var_os(CHILD_PROCESS_ENV).is_some_and(|marker| marker == "1")
}

/// Whether `name` is one of `names`. Windows ignores case in variable names.
#[cfg(any(feature = "serve", feature = "native"))]
pub(crate) fn is_one_of(name: &OsStr, names: &[&str]) -> bool {
    names.iter().any(|known| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(known)
        } else {
            name == *known
        }
    })
}

/// Removes every name in `names` from the process environment, when this
/// process runs only the calling thread.
#[cfg(any(feature = "serve", feature = "native"))]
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
    ensure_single_threaded()?;
    Ok(change())
}

#[cfg(windows)]
fn ensure_single_threaded() -> Result<(), OtherThreads> {
    Ok(())
}

/// A joined thread is still counted until the kernel releases it, which can
/// trail the join: macOS reaps it later, and Linux wakes the joiner before the
/// exiting thread leaves `/proc/self/stat`. A count above one is read again
/// for a short while before it refuses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure_single_threaded() -> Result<(), OtherThreads> {
    const SETTLE: Duration = Duration::from_millis(100);

    let started = Instant::now();
    loop {
        match thread_count() {
            Some(threads) if threads > 1 && started.elapsed() < SETTLE => {
                std::thread::sleep(Duration::from_millis(1));
            }
            threads => return ensure_one_thread(threads),
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn ensure_single_threaded() -> Result<(), OtherThreads> {
    Err(OtherThreads::Unknown)
}

#[cfg(not(windows))]
fn ensure_one_thread(threads: Option<usize>) -> Result<(), OtherThreads> {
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
        assert!(ensure_one_thread(Some(1)).is_ok());
        assert!(matches!(
            ensure_one_thread(Some(2)),
            Err(OtherThreads::Running(2))
        ));
        assert!(matches!(
            ensure_one_thread(None),
            Err(OtherThreads::Unknown)
        ));
    }
}
