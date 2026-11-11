//! `php-config --libs`, run with a deadline, a capture limit and cleanup of
//! what it started.
//!
//! The output is accepted only once stdout reached end of file and the process
//! exited successfully, both within the deadline, and only as UTF-8. On Unix
//! the query runs in its own process group, killed on every path while the
//! exited child still holds its pid, so a descendant that stays in the group
//! does not survive the query. A descendant that leaves the group (`setsid`) is
//! out of reach, and so is the group when a signal ends the caller mid-query.

use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::string::FromUtf8Error;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// Where a PHP prefix keeps `php-config`, relative to the prefix.
pub const PHP_CONFIG: &str = "bin/php-config";

const DEADLINE: Duration = Duration::from_secs(10);
const CAPTURE_LIMIT: usize = 1024 * 1024;

/// Why `php-config --libs` produced no accepted output.
#[derive(Debug)]
#[non_exhaustive]
pub enum PhpConfigQueryError {
    /// The executable could not be started.
    Spawn {
        /// The `php-config` that was run.
        path: PathBuf,
        /// The operating-system error.
        source: io::Error,
    },
    /// Reading its stdout failed.
    Read {
        /// The `php-config` that was run.
        path: PathBuf,
        /// The operating-system error.
        source: io::Error,
    },
    /// Waiting for it to exit failed.
    Wait {
        /// The `php-config` that was run.
        path: PathBuf,
        /// The operating-system error.
        source: io::Error,
    },
    /// Stdout did not reach end of file, or the process did not exit, within
    /// the deadline.
    TimedOut {
        /// The `php-config` that was run.
        path: PathBuf,
        /// The deadline.
        deadline: Duration,
    },
    /// Stdout carried more than the capture limit.
    OutputTooLarge {
        /// The `php-config` that was run.
        path: PathBuf,
        /// The most bytes accepted.
        limit: usize,
    },
    /// The process exited unsuccessfully.
    Failed {
        /// The `php-config` that was run.
        path: PathBuf,
        /// Its exit status.
        status: ExitStatus,
    },
    /// Stdout is not UTF-8.
    NotUtf8 {
        /// The `php-config` that was run.
        path: PathBuf,
        /// The decoding error.
        source: FromUtf8Error,
    },
}

impl fmt::Display for PhpConfigQueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { path, source } => {
                write!(
                    formatter,
                    "{} --libs could not start: {source}",
                    path.display()
                )
            }
            Self::Read { path, source } => {
                write!(
                    formatter,
                    "{} --libs: reading stdout: {source}",
                    path.display()
                )
            }
            Self::Wait { path, source } => {
                write!(
                    formatter,
                    "{} --libs: waiting for its exit: {source}",
                    path.display()
                )
            }
            Self::TimedOut { path, deadline } => write!(
                formatter,
                "{} --libs did not finish within {deadline:?}",
                path.display()
            ),
            Self::OutputTooLarge { path, limit } => write!(
                formatter,
                "{} --libs wrote more than {limit} bytes",
                path.display()
            ),
            Self::Failed { path, status } => {
                write!(formatter, "{} --libs exited with {status}", path.display())
            }
            Self::NotUtf8 { path, source } => write!(
                formatter,
                "{} --libs returned non-UTF-8 output: {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for PhpConfigQueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::Read { source, .. } | Self::Wait { source, .. } => {
                Some(source)
            }
            Self::NotUtf8 { source, .. } => Some(source),
            Self::TimedOut { .. } | Self::OutputTooLarge { .. } | Self::Failed { .. } => None,
        }
    }
}

/// Runs `php_config --libs` and returns its stdout.
///
/// # Errors
///
/// Returns [`PhpConfigQueryError`] when the process cannot start, its stdout
/// passes 1 MiB, it does not close stdout and exit within 10 seconds, it exits
/// unsuccessfully, or its stdout is not UTF-8.
pub fn query_libs(php_config: &Path) -> Result<String, PhpConfigQueryError> {
    query(php_config, DEADLINE, CAPTURE_LIMIT)
}

fn query(
    path: &Path,
    deadline: Duration,
    capture_limit: usize,
) -> Result<String, PhpConfigQueryError> {
    let mut command = Command::new(path);
    command
        .arg("--libs")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let started = Instant::now();
    let mut child = command
        .spawn()
        .map_err(|source| PhpConfigQueryError::Spawn {
            path: path.to_path_buf(),
            source,
        })?;
    let stdout = child.stdout.take().expect("stdout is piped");

    // A reader thread, so the deadline holds while a read blocks. One byte
    // past the limit proves the output too large without reading the rest.
    let (sender, receiver) = mpsc::channel();
    let limit = u64::try_from(capture_limit)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout.take(limit).read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(read);
    });

    let timed_out = || PhpConfigQueryError::TimedOut {
        path: path.to_path_buf(),
        deadline,
    };
    let mut reaped = false;
    let captured = match receiver.recv_timeout(deadline) {
        Ok(Ok(bytes)) if bytes.len() > capture_limit => Err(PhpConfigQueryError::OutputTooLarge {
            path: path.to_path_buf(),
            limit: capture_limit,
        }),
        Ok(Ok(bytes)) => match exited(&mut child, started + deadline) {
            Ok(true) => {
                reaped = EXIT_CHECK_REAPS;
                Ok(bytes)
            }
            Ok(false) => Err(timed_out()),
            Err(source) => Err(PhpConfigQueryError::Wait {
                path: path.to_path_buf(),
                source,
            }),
        },
        Ok(Err(source)) => Err(PhpConfigQueryError::Read {
            path: path.to_path_buf(),
            source,
        }),
        Err(RecvTimeoutError::Timeout) => Err(timed_out()),
        Err(RecvTimeoutError::Disconnected) => Err(PhpConfigQueryError::Read {
            path: path.to_path_buf(),
            source: io::Error::other("the stdout reader stopped"),
        }),
    };
    let status = end(&mut child, reaped);
    let bytes = captured?;
    match status {
        Ok(status) if status.success() => {
            String::from_utf8(bytes).map_err(|source| PhpConfigQueryError::NotUtf8 {
                path: path.to_path_buf(),
                source,
            })
        }
        Ok(status) => Err(PhpConfigQueryError::Failed {
            path: path.to_path_buf(),
            status,
        }),
        Err(source) => Err(PhpConfigQueryError::Wait {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Whether [`exited_now`] reaps a child it sees exit. On Linux and macOS it
/// does not, so the child's pid, and with it the group id, stays reserved for
/// [`end`].
const EXIT_CHECK_REAPS: bool = cfg!(not(any(target_os = "linux", target_os = "macos")));

/// Whether the child exited before `deadline`.
fn exited(child: &mut Child, deadline: Instant) -> io::Result<bool> {
    loop {
        if exited_now(child)? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exited_now(child: &mut Child) -> io::Result<bool> {
    // SAFETY: an all-zero `siginfo_t` is a valid out-parameter for `waitid`.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `waitid` writes only `info`; `WNOWAIT` leaves the child for
    // `Child::wait` to reap.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `waitid` filled `info`; with `WNOHANG` and no exit, `si_pid` is 0.
    Ok(unsafe { info.si_pid() } != 0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exited_now(child: &mut Child) -> io::Result<bool> {
    child.try_wait().map(|status| status.is_some())
}

/// Kills the query's process group while the unreaped child still holds its
/// id, then kills and reaps the child. Once `reaped`, the id may name another
/// group, so the group is left alone.
fn end(child: &mut Child, reaped: bool) -> io::Result<ExitStatus> {
    #[cfg(unix)]
    if !reaped && let Ok(group) = libc::pid_t::try_from(child.id()) {
        // SAFETY: `killpg` takes the id of the group this query created, which
        // the unreaped child keeps from reuse; an empty group fails with ESRCH.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }
    let _ = child.kill();
    child.wait()
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// For the cases that must time out; the others take the real deadline.
    const SHORT: Duration = Duration::from_secs(1);

    fn script(directory: &Path, body: &str) -> PathBuf {
        let path = directory.join("php-config");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write php-config");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    /// Whether the process whose pid `pid_file` holds is still alive.
    fn alive(pid_file: &Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        let pid: libc::pid_t = loop {
            if let Some(pid) = fs::read_to_string(pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "no pid in {}",
                pid_file.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        // A killed child stays a zombie until init reaps it; give it a moment.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: signal 0 only checks that the pid exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return false;
            }
            if Instant::now() >= deadline {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_output_is_stdout_exactly() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(temp.path(), "printf ' -lz -lm\\n'; echo noise >&2");
        assert_eq!(query_libs(&path).expect("query"), " -lz -lm\n");
    }

    #[test]
    fn output_past_a_pipe_buffer_is_read_whole() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(temp.path(), "head -c 200000 /dev/zero | tr '\\0' x");
        let output = query_libs(&path).expect("query");
        assert_eq!(output.len(), 200_000);
        assert!(output.bytes().all(|byte| byte == b'x'));
    }

    #[test]
    fn an_unsuccessful_exit_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(temp.path(), "printf ' -lz'; exit 3");
        assert!(matches!(
            query_libs(&path),
            Err(PhpConfigQueryError::Failed { status, .. }) if status.code() == Some(3)
        ));
    }

    #[test]
    fn non_utf8_output_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(temp.path(), "printf '\\377'");
        let error = query_libs(&path).expect_err("non-UTF-8");
        assert!(matches!(error, PhpConfigQueryError::NotUtf8 { .. }));
        assert!(error.to_string().contains("non-UTF-8 output"), "{error}");
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn a_missing_executable_cannot_start() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(matches!(
            query_libs(&temp.path().join("absent")),
            Err(PhpConfigQueryError::Spawn { .. })
        ));
    }

    #[test]
    fn a_start_failure_carries_its_operating_system_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let error = query_libs(&temp.path().join("absent")).expect_err("absent");
        let source = std::error::Error::source(&error).expect("source");
        assert!(source.downcast_ref::<io::Error>().is_some());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_exit_check_on_a_reaped_child_is_an_error() {
        let mut child = Command::new("true").spawn().expect("spawn");
        child.wait().expect("wait");
        assert!(exited_now(&mut child).is_err());
    }

    #[test]
    fn ending_kills_the_group_only_while_the_child_is_unreaped() {
        let temp = tempfile::tempdir().expect("tempdir");
        for reaped in [false, true] {
            let pid_file = temp.path().join(format!("pid-{reaped}"));
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(format!(
                "sleep 30 >/dev/null 2>&1 & echo $! > '{}'",
                pid_file.display()
            ));
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            let mut child = command.spawn().expect("spawn");
            assert!(alive(&pid_file));

            end(&mut child, reaped).expect("end");

            assert_eq!(alive(&pid_file), reaped, "reaped: {reaped}");
            if reaped {
                let pid: libc::pid_t = fs::read_to_string(&pid_file)
                    .expect("pid")
                    .trim()
                    .parse()
                    .expect("pid");
                // SAFETY: SIGKILL to the test's own descendant, which is alive.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }

    #[test]
    fn output_past_the_capture_limit_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(temp.path(), "printf '123456789'");
        assert!(matches!(
            query(&path, DEADLINE, 8),
            Err(PhpConfigQueryError::OutputTooLarge { limit: 8, .. })
        ));
        assert_eq!(
            query(&path, DEADLINE, 9).expect("at the limit"),
            "123456789"
        );
    }

    #[test]
    fn closing_stdout_early_and_staying_is_refused_and_ended() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("pid");
        let path = script(
            temp.path(),
            &format!(
                "sleep 30 >/dev/null & echo $! > '{}'; printf ' -lz'; exec 1>&-; wait",
                pid_file.display()
            ),
        );
        let started = Instant::now();
        assert!(matches!(
            query(&path, SHORT, CAPTURE_LIMIT),
            Err(PhpConfigQueryError::TimedOut { .. })
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!alive(&pid_file), "the group outlived its query");
    }

    #[test]
    fn a_descendant_holding_stdout_is_refused_and_ended() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("pid");
        let path = script(
            temp.path(),
            &format!(
                "sleep 30 & echo $! > '{}'; printf ' -lz'; exit 0",
                pid_file.display()
            ),
        );
        let started = Instant::now();
        assert!(matches!(
            query(&path, SHORT, CAPTURE_LIMIT),
            Err(PhpConfigQueryError::TimedOut { .. })
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!alive(&pid_file), "the descendant outlived the query");
    }

    /// Only where the exit check leaves the child unreaped: elsewhere its
    /// group id is free once it is reaped, and the descendant is left running.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_descendant_left_behind_after_success_is_ended() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("pid");
        let path = script(
            temp.path(),
            &format!(
                "sleep 30 >/dev/null 2>&1 & echo $! > '{}'; printf ' -lz'",
                pid_file.display()
            ),
        );
        assert_eq!(
            query(&path, DEADLINE, CAPTURE_LIMIT).expect("query"),
            " -lz"
        );
        assert!(!alive(&pid_file), "the descendant outlived the query");
    }
}
