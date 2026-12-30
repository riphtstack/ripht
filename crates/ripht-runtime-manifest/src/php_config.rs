//! Runs `bin/php-config --libs` with a 10-second timeout, a 1 MiB output cap,
//! and process-group cleanup.
//!
//! Used on macOS when a static PHP prefix does not ship a staged
//! `lib/ripht-link-plan.json`. Output is accepted only when stdout reaches EOF
//! and the child exits with status 0 within the timeout, and decodes as UTF-8.
//! On Unix the child runs in its own process group, which is sent `SIGKILL`
//! before reaping so helper subshells do not outlive the query.

use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::string::FromUtf8Error;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// Prefix-relative path to the `php-config` helper script (`"bin/php-config"`).
pub const PHP_CONFIG: &str = "bin/php-config";

const DEADLINE: Duration = Duration::from_secs(10);
const CAPTURE_LIMIT: usize = 1024 * 1024;

/// Error returned by [`query_libs`] when `php-config --libs` fails to produce
/// valid output.
#[derive(Debug)]
#[non_exhaustive]
pub enum PhpConfigQueryError {
    /// Failed to spawn the `php-config` executable.
    Spawn {
        /// Path to the `php-config` executable.
        path: PathBuf,
        /// Underlying operating-system error.
        source: io::Error,
    },
    /// Failed while reading `php-config` stdout.
    Read {
        /// Path to the `php-config` executable.
        path: PathBuf,
        /// Underlying operating-system error.
        source: io::Error,
    },
    /// Failed while waiting for the child process to exit.
    Wait {
        /// Path to the `php-config` executable.
        path: PathBuf,
        /// Underlying operating-system error.
        source: io::Error,
    },
    /// Stdout did not reach EOF or the process did not exit within the timeout
    /// (10 seconds).
    TimedOut {
        /// Path to the `php-config` executable.
        path: PathBuf,
        /// Elapsed timeout limit.
        deadline: Duration,
    },
    /// Stdout exceeded the 1 MiB capture limit.
    OutputTooLarge {
        /// Path to the `php-config` executable.
        path: PathBuf,
        /// Maximum number of bytes accepted.
        limit: usize,
    },
    /// `php-config` exited with a non-zero status or signal.
    Failed {
        /// Path to the `php-config` executable.
        path: PathBuf,
        /// Process exit status.
        status: ExitStatus,
    },
    /// Stdout was not valid UTF-8.
    NotUtf8 {
        /// Path to the `php-config` executable.
        path: PathBuf,
        /// UTF-8 decoding error.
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

/// Runs `<php_config> --libs` (with stdin and stderr redirected to null) and
/// returns its UTF-8 stdout.
///
/// Enforces a 10-second timeout and a 1 MiB output limit, terminating the
/// child's process group on Unix before returning.
///
/// # Errors
///
/// Returns [`PhpConfigQueryError`] if spawning fails, stdout exceeds 1 MiB,
/// stdout or exit does not finish within 10 seconds, the exit status is
/// non-zero, or stdout is not valid UTF-8.
pub fn query_libs(php_config: &Path) -> Result<String, PhpConfigQueryError> {
    Query::start(libs_command(php_config), CAPTURE_LIMIT)?.finish(DEADLINE)
}

/// `php_config --libs` with stdin and stderr discarded.
fn libs_command(php_config: &Path) -> Command {
    let mut command = Command::new(php_config);
    command
        .arg("--libs")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// A started query: the child, in its own process group, and a thread reading
/// its stdout.
struct Query {
    path: PathBuf,
    child: Child,
    capture_limit: usize,
    output: mpsc::Receiver<io::Result<Vec<u8>>>,
}

impl Query {
    fn start(mut command: Command, capture_limit: usize) -> Result<Self, PhpConfigQueryError> {
        let path = PathBuf::from(command.get_program());
        command.stdout(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(source) => return Err(PhpConfigQueryError::Spawn { path, source }),
        };
        let stdout = child.stdout.take().expect("stdout is piped");

        // A reader thread, so the deadline holds while a read blocks. One byte
        // past the limit proves the output too large without reading the rest.
        let (sender, output) = mpsc::channel();
        let limit = u64::try_from(capture_limit)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = stdout.take(limit).read_to_end(&mut bytes).map(|_| bytes);
            let _ = sender.send(read);
        });

        Ok(Self {
            path,
            child,
            capture_limit,
            output,
        })
    }

    /// Accepts the output once stdout reached end of file and the child
    /// exited, both within `deadline` from now, then ends the group.
    fn finish(mut self, deadline: Duration) -> Result<String, PhpConfigQueryError> {
        let started = Instant::now();
        let path = self.path;
        let timed_out = || PhpConfigQueryError::TimedOut {
            path: path.clone(),
            deadline,
        };
        let mut reaped = false;
        let captured = match self.output.recv_timeout(deadline) {
            Ok(Ok(bytes)) if bytes.len() > self.capture_limit => {
                Err(PhpConfigQueryError::OutputTooLarge {
                    path: path.clone(),
                    limit: self.capture_limit,
                })
            }
            Ok(Ok(bytes)) => match exited(&mut self.child, started + deadline) {
                Ok(true) => {
                    reaped = EXIT_CHECK_REAPS;
                    Ok(bytes)
                }
                Ok(false) => Err(timed_out()),
                Err(source) => Err(PhpConfigQueryError::Wait {
                    path: path.clone(),
                    source,
                }),
            },
            Ok(Err(source)) => Err(PhpConfigQueryError::Read {
                path: path.clone(),
                source,
            }),
            Err(RecvTimeoutError::Timeout) => Err(timed_out()),
            Err(RecvTimeoutError::Disconnected) => Err(PhpConfigQueryError::Read {
                path: path.clone(),
                source: io::Error::other("the stdout reader stopped"),
            }),
        };
        let status = end(&mut self.child, reaped);
        let bytes = captured?;
        match status {
            Ok(status) if status.success() => String::from_utf8(bytes)
                .map_err(|source| PhpConfigQueryError::NotUtf8 { path, source }),
            Ok(status) => Err(PhpConfigQueryError::Failed { path, status }),
            Err(source) => Err(PhpConfigQueryError::Wait { path, source }),
        }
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
    Ok(unsafe { info.si_pid() } != 0 && info.si_code != libc::CLD_STOPPED)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exited_now(child: &mut Child) -> io::Result<bool> {
    child.try_wait().map(|status| status.is_some())
}

/// Kills the query's process group while the unreaped child still holds its
/// id, then kills and reaps the child. Once `reaped`, the id may name another
/// group, so the group is left alone.
fn end(
    child: &mut Child,
    #[cfg_attr(not(unix), expect(unused_variables))] reaped: bool,
) -> io::Result<ExitStatus> {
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
    use std::io::{BufRead, BufReader};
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

    /// Starts `script` and waits for the pid it prints to stderr, so a deadline
    /// armed afterwards measures the query rather than process startup, which
    /// on macOS includes a scan of every newly written executable.
    fn started(script: &Path) -> (Query, libc::pid_t) {
        let mut command = libs_command(script);
        command.stderr(Stdio::piped());
        let mut query = Query::start(command, CAPTURE_LIMIT).expect("start");
        let mut line = String::new();
        BufReader::new(query.child.stderr.take().expect("stderr is piped"))
            .read_line(&mut line)
            .expect("read the pid");
        let pid = line.trim().parse().expect("the script prints a pid");
        (query, pid)
    }

    /// Whether `pid` runs; a zombie has ended.
    fn running(pid: libc::pid_t) -> bool {
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        output.stdout.first().is_some_and(|state| *state != b'Z')
    }

    /// Whether `pid` ends within two seconds.
    fn ends(pid: libc::pid_t) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while running(pid) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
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
    fn a_stopped_query_has_not_exited() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "kill -STOP $$"])
            .spawn()
            .unwrap();
        // SAFETY: waitid fills the status for this child without consuming its stop.
        let mut status = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        // SAFETY: status is a valid out-parameter.
        let event = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                &mut status,
                libc::WSTOPPED | libc::WNOWAIT,
            )
        };
        let exited = exited_now(&mut child);
        let _ = child.kill();
        child.wait().unwrap();
        assert_eq!(event, 0);
        assert_eq!(status.si_code, libc::CLD_STOPPED);
        assert!(!exited.unwrap());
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
        for reaped in [false, true] {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "sleep 30 >/dev/null 2>&1 & echo $!"])
                .stdout(Stdio::piped());
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            let mut child = command.spawn().expect("spawn");
            let mut line = String::new();
            BufReader::new(child.stdout.take().expect("stdout is piped"))
                .read_line(&mut line)
                .expect("read the pid");
            let pid: libc::pid_t = line.trim().parse().expect("pid");

            end(&mut child, reaped).expect("end");

            assert_eq!(ends(pid), !reaped, "reaped: {reaped}");
            if reaped {
                // SAFETY: SIGKILL to the test's own descendant, which is alive.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }

    #[test]
    fn output_past_the_capture_limit_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(temp.path(), "printf '123456789'");
        let query = |limit| Query::start(libs_command(&path), limit)?.finish(DEADLINE);
        assert!(matches!(
            query(8),
            Err(PhpConfigQueryError::OutputTooLarge { limit: 8, .. })
        ));
        assert_eq!(query(9).expect("at the limit"), "123456789");
    }

    #[test]
    fn an_exit_shortly_after_closing_stdout_is_accepted() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(temp.path(), "printf ' -lz'; exec 1>&-; sleep 0.2");
        assert_eq!(query_libs(&path).expect("query"), " -lz");
    }

    #[test]
    fn closing_stdout_early_and_staying_is_refused_and_ended() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(
            temp.path(),
            "sleep 30 >/dev/null 2>&1 & echo $! >&2; printf ' -lz'; exec 1>&-; wait",
        );
        let (query, pid) = started(&path);
        let finishing = Instant::now();
        assert!(matches!(
            query.finish(SHORT),
            Err(PhpConfigQueryError::TimedOut { .. })
        ));
        assert!(finishing.elapsed() < Duration::from_secs(5));
        assert!(ends(pid), "the group outlived its query");
    }

    #[test]
    fn a_descendant_holding_stdout_is_refused_and_ended() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(
            temp.path(),
            "sleep 30 2>/dev/null & echo $! >&2; printf ' -lz'; exit 0",
        );
        let (query, pid) = started(&path);
        let finishing = Instant::now();
        assert!(matches!(
            query.finish(SHORT),
            Err(PhpConfigQueryError::TimedOut { .. })
        ));
        assert!(finishing.elapsed() < Duration::from_secs(5));
        assert!(ends(pid), "the descendant outlived the query");
    }

    /// Only where the exit check leaves the child unreaped: elsewhere its
    /// group id is free once it is reaped, and the descendant is left running.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_descendant_left_behind_after_success_is_ended() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = script(
            temp.path(),
            "sleep 30 >/dev/null 2>&1 & echo $! >&2; printf ' -lz'",
        );
        let (query, pid) = started(&path);
        assert_eq!(query.finish(DEADLINE).expect("query"), " -lz");
        assert!(ends(pid), "the descendant outlived the query");
    }
}
