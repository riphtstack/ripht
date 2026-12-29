//! Unix child spawning and inherited socket validation for `ripht_process_run`.
//!
//! Spawns the child executable with only stdin (`/dev/null`), stdout, stderr,
//! and the single control socket open (`posix_spawn` with
//! `POSIX_SPAWN_CLOEXEC_DEFAULT` on macOS; `close_range`/`FD_CLOEXEC` before
//! `execve` on Linux), and reads the child preamble within [`PREAMBLE_TIMEOUT`].

use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::{
    CHILD_SOCKET_ENV, ChildBootError, Environment, PREAMBLE_TIMEOUT, Preamble, read_preamble,
};
use crate::extension::floor::sys::unix::set_cloexec;

const SHUTDOWN_SIGNALS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGTERM];

/// The signal mask a child starts with, whichever thread starts it: empty, or
/// `SIGINT` and `SIGTERM` when this process leaves them to its host. Such a child
/// calls [`unblock_shutdown_signals`] once it leaves them to the host too.
fn starting_mask() -> libc::sigset_t {
    if super::shutdown_host().is_some() {
        signal_set(&SHUTDOWN_SIGNALS)
    } else {
        signal_set(&[])
    }
}

/// Lets the signals through that [`starting_mask`] blocked.
#[cfg(feature = "serve")]
pub(super) fn unblock_shutdown_signals() {
    let blocked = signal_set(&SHUTDOWN_SIGNALS);

    // SAFETY: `blocked` is initialized, and the previous mask is not asked for.
    unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const blocked, std::ptr::null_mut()) };
}

fn signal_set(signals: &[libc::c_int]) -> libc::sigset_t {
    // SAFETY: an all-zero `sigset_t` is a valid value for `sigemptyset` to fill, and
    // `sigaddset` then changes the initialized set.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();

        libc::sigemptyset(&raw mut set);
        for &signal in signals {
            libc::sigaddset(&raw mut set, signal);
        }
        set
    }
}

/// The program this process runs, whatever file has its name by now.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(super) struct OwnProgram;

#[cfg(target_os = "linux")]
impl OwnProgram {
    const PATH: &str = "/proc/self/exe";

    pub(super) fn of_this_process() -> Self {
        Self
    }

    /// The path that starts the program.
    pub(super) fn path(&self) -> Result<PathBuf, String> {
        Ok(PathBuf::from(Self::PATH))
    }
}

/// The program this process runs, known by the device and inode of its file.
#[cfg(target_os = "macos")]
#[derive(Clone)]
pub(super) struct OwnProgram(Option<(u64, u64)>);

#[cfg(target_os = "macos")]
impl OwnProgram {
    /// The file this process runs, asked before an update can replace it.
    pub(super) fn of_this_process() -> Self {
        let file = std::env::current_exe().and_then(|program| device_and_inode(&program));

        Self(file.ok())
    }

    /// The path that starts the program.
    ///
    /// # Errors
    ///
    /// Refuses a path where another file is by now: macOS starts a program only by its
    /// path.
    pub(super) fn path(&self) -> Result<PathBuf, String> {
        let program = std::env::current_exe().map_err(|error| format!("current_exe: {error}"))?;

        if device_and_inode(&program).ok() != self.0 {
            return Err(format!(
                "program executable {} was replaced; restart the program",
                program.display()
            ));
        }

        Ok(program)
    }
}

#[cfg(target_os = "macos")]
fn device_and_inode(file: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    file.metadata().map(|file| (file.dev(), file.ino()))
}

/// Where the macOS child finds its socket: the first descriptor after stderr.
#[cfg(target_os = "macos")]
const CHILD_DESCRIPTOR: RawFd = 3;

/// The descriptor number the child finds its socket at: a fixed number on macOS,
/// where the spawn places it there, and the parent's own number on Linux, where the
/// child keeps it.
#[cfg(target_os = "macos")]
pub(super) fn child_descriptor(_child_end: &OwnedFd) -> RawFd {
    CHILD_DESCRIPTOR
}

/// The descriptor number the child finds its socket at: a fixed number on macOS,
/// where the spawn places it there, and the parent's own number on Linux, where the
/// child keeps it.
#[cfg(target_os = "linux")]
pub(super) fn child_descriptor(child_end: &OwnedFd) -> RawFd {
    child_end.as_raw_fd()
}

/// Spawns `program` with `args` in `directory` (the parent's own when `None`), with
/// the environment `inherited` plus `env` and [`CHILD_SOCKET_ENV`], and returns its
/// pid.
///
/// The child holds exactly four descriptors: stdin on `/dev/null`, the parent's
/// stdout and stderr, and `child_end` at [`child_descriptor`]. Every other
/// descriptor stays behind, including one another thread opened without `CLOEXEC`
/// while this spawn ran. `posix_spawn` with `POSIX_SPAWN_CLOEXEC_DEFAULT` closes
/// everything its file actions did not name, and the socket is named by a `dup2` to
/// [`CHILD_DESCRIPTOR`], which also clears its `CLOEXEC`. The child starts with
/// [`starting_mask`] and `SIGPIPE` at its default action.
///
/// # Errors
///
/// Returns the error a spawn call reported; nothing was started then.
#[cfg(target_os = "macos")]
pub(super) fn spawn(
    program: &Path,
    args: &[&OsStr],
    directory: Option<&Path>,
    inherited: &Environment,
    env: &[(&str, &str)],
    child_end: &OwnedFd,
) -> io::Result<u32> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let program = CString::new(program.as_os_str().as_bytes())?;
    let args = args
        .iter()
        .map(|arg| CString::new(arg.as_bytes()))
        .collect::<Result<Vec<_>, _>>()?;
    let descriptor = child_descriptor(child_end).to_string();
    let environment = environment(inherited, env, &descriptor);

    let argv: Vec<*mut libc::c_char> = std::iter::once(&program)
        .chain(&args)
        .map(|arg| arg.as_ptr().cast_mut())
        .chain(std::iter::once(std::ptr::null_mut()))
        .collect();
    let envp: Vec<*mut libc::c_char> = environment
        .iter()
        .map(|entry| entry.as_ptr().cast_mut())
        .chain(std::iter::once(std::ptr::null_mut()))
        .collect();

    let directory = directory
        .map(|directory| CString::new(directory.as_os_str().as_bytes()))
        .transpose()?;
    let actions = FileActions::for_child(child_end.as_raw_fd(), directory.as_deref())?;
    let attributes = Attributes::closing_by_default()?;
    let mut pid: libc::pid_t = 0;

    // SAFETY: every pointer is valid for the call: `program`, `argv` and `envp`
    // are NUL-terminated strings and NULL-terminated arrays kept alive by the
    // locals above, and `actions` and `attributes` are initialized and outlive it.
    let spawned = unsafe {
        libc::posix_spawn(
            &raw mut pid,
            program.as_ptr(),
            actions.as_ptr(),
            attributes.as_ptr(),
            argv.as_ptr(),
            envp.as_ptr(),
        )
    };

    if spawned != 0 {
        return Err(io::Error::from_raw_os_error(spawned));
    }

    Ok(pid.unsigned_abs())
}

/// The parent's environment with `overrides` and `CHILD_SOCKET_ENV=<descriptor>`
/// set, each a `KEY=VALUE` string. An entry that holds a NUL byte cannot cross an
/// `execve` and is left out.
#[cfg(target_os = "macos")]
fn environment(
    inherited: &Environment,
    overrides: &[(&str, &str)],
    descriptor: &str,
) -> Vec<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;

    let overrides: Vec<(&str, &str)> = overrides
        .iter()
        .copied()
        .chain(std::iter::once((CHILD_SOCKET_ENV, descriptor)))
        .collect();
    let entry = |key: &[u8], value: &[u8]| {
        let mut entry = Vec::with_capacity(key.len() + 1 + value.len());

        entry.extend_from_slice(key);
        entry.push(b'=');
        entry.extend_from_slice(value);
        entry
    };
    let inherited = inherited.iter().filter(|(key, _)| {
        !overrides
            .iter()
            .any(|(name, _)| key.as_bytes() == name.as_bytes())
    });

    inherited
        .map(|(key, value)| entry(key.as_bytes(), value.as_bytes()))
        .chain(
            overrides
                .iter()
                .map(|(key, value)| entry(key.as_bytes(), value.as_bytes())),
        )
        .filter_map(|entry| std::ffi::CString::new(entry).ok())
        .collect()
}

// Not in `libc`.
#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// Marks `fd` to stay open in a `POSIX_SPAWN_CLOEXEC_DEFAULT` child, as it is in
    /// the parent. macOS 10.7 and later.
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;

    /// Starts the child in `path`, which the call copies. macOS 10.15 and later; its
    /// replacement without `_np` needs macOS 26.
    fn posix_spawn_file_actions_addchdir_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        path: *const libc::c_char,
    ) -> libc::c_int;
}

/// A `posix_spawn_file_actions_t`, destroyed on drop.
#[cfg(target_os = "macos")]
struct FileActions(libc::posix_spawn_file_actions_t);

#[cfg(target_os = "macos")]
impl FileActions {
    /// stdin from `/dev/null`, stdout and stderr kept when open, and `socket` at
    /// [`CHILD_DESCRIPTOR`]. The `dup2` runs first, so the socket is in place
    /// before stdin is opened even when it occupies a standard descriptor number.
    /// The child starts in `directory`.
    fn for_child(socket: RawFd, directory: Option<&std::ffi::CStr>) -> io::Result<Self> {
        let mut actions = Self(std::ptr::null_mut());

        // SAFETY: `actions.0` is a valid out pointer; on success the value is
        // destroyed by `Drop`, and on failure `Drop` destroys a null value, which
        // macOS refuses with `EINVAL` and nothing else.
        ensure_zero(unsafe { libc::posix_spawn_file_actions_init(&raw mut actions.0) })?;

        if socket == CHILD_DESCRIPTOR {
            // SAFETY: `actions` is initialized; the call only records an action.
            ensure_zero(unsafe {
                posix_spawn_file_actions_addinherit_np(&raw mut actions.0, CHILD_DESCRIPTOR)
            })?;
        } else {
            // SAFETY: `actions` is initialized; the call only records an action.
            ensure_zero(unsafe {
                libc::posix_spawn_file_actions_adddup2(&raw mut actions.0, socket, CHILD_DESCRIPTOR)
            })?;
        }

        // SAFETY: `actions` is initialized and the path is a NUL-terminated
        // literal; the call copies it.
        ensure_zero(unsafe {
            libc::posix_spawn_file_actions_addopen(
                &raw mut actions.0,
                libc::STDIN_FILENO,
                c"/dev/null".as_ptr(),
                libc::O_RDONLY,
                0,
            )
        })?;

        for stream in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            if stream == socket || !is_open(stream) {
                continue;
            }

            // SAFETY: `actions` is initialized; the call only records an action.
            ensure_zero(unsafe {
                posix_spawn_file_actions_addinherit_np(&raw mut actions.0, stream)
            })?;
        }

        if let Some(directory) = directory {
            // SAFETY: `actions` is initialized and `directory` is NUL-terminated; the
            // call copies it.
            ensure_zero(unsafe {
                posix_spawn_file_actions_addchdir_np(&raw mut actions.0, directory.as_ptr())
            })?;
        }

        Ok(actions)
    }

    fn as_ptr(&self) -> *const libc::posix_spawn_file_actions_t {
        &raw const self.0
    }
}

#[cfg(target_os = "macos")]
impl Drop for FileActions {
    fn drop(&mut self) {
        // SAFETY: `self.0` was initialized by `posix_spawn_file_actions_init` or is
        // null, which the call refuses without touching memory.
        unsafe {
            libc::posix_spawn_file_actions_destroy(&raw mut self.0);
        }
    }
}

/// A `posix_spawnattr_t`, destroyed on drop.
#[cfg(target_os = "macos")]
struct Attributes(libc::posix_spawnattr_t);

#[cfg(target_os = "macos")]
impl Attributes {
    /// `POSIX_SPAWN_CLOEXEC_DEFAULT`, [`starting_mask`], and `SIGPIPE` reset to its
    /// default action.
    fn closing_by_default() -> io::Result<Self> {
        let mut attributes = Self(std::ptr::null_mut());

        // SAFETY: `attributes.0` is a valid out pointer; `Drop` destroys it.
        ensure_zero(unsafe { libc::posix_spawnattr_init(&raw mut attributes.0) })?;

        let flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT
            | libc::POSIX_SPAWN_SETSIGMASK
            | libc::POSIX_SPAWN_SETSIGDEF;

        let blocked = starting_mask();
        let reset = signal_set(&[libc::SIGPIPE]);

        // SAFETY: both sets are initialized, and so is `attributes`; each setter
        // copies what it is given.
        unsafe {
            ensure_zero(libc::posix_spawnattr_setsigmask(
                &raw mut attributes.0,
                &raw const blocked,
            ))?;
            ensure_zero(libc::posix_spawnattr_setsigdefault(
                &raw mut attributes.0,
                &raw const reset,
            ))?;
            ensure_zero(libc::posix_spawnattr_setflags(
                &raw mut attributes.0,
                flags as libc::c_short,
            ))?;
        }

        Ok(attributes)
    }

    fn as_ptr(&self) -> *const libc::posix_spawnattr_t {
        &raw const self.0
    }
}

#[cfg(target_os = "macos")]
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: `self.0` was initialized by `posix_spawnattr_init` or is null,
        // which the call refuses without touching memory.
        unsafe {
            libc::posix_spawnattr_destroy(&raw mut self.0);
        }
    }
}

/// A `posix_spawn*` return value as a result: zero, or an errno.
#[cfg(target_os = "macos")]
pub(crate) fn ensure_zero(returned: libc::c_int) -> io::Result<()> {
    if returned == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(returned))
    }
}

/// Whether `fd` is an open descriptor in this process.
#[cfg(target_os = "macos")]
fn is_open(fd: RawFd) -> bool {
    // SAFETY: `F_GETFD` only reads the descriptor's flags.
    unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
}

/// Spawns `program` with `args` in `directory` (the parent's own when `None`), with
/// the environment `inherited` plus `env` and [`CHILD_SOCKET_ENV`], and returns its
/// pid.
///
/// The child holds exactly four descriptors: stdin on `/dev/null`, the parent's
/// stdout and stderr, and `child_end` at its own number. Every other descriptor
/// stays behind, including one another thread opened without `CLOEXEC` while this
/// spawn ran: between the fork and the `execve`, the child marks every descriptor
/// from 3 up `CLOEXEC` and then clears the flag on `child_end` alone.
///
/// # Errors
///
/// Returns the error the fork, the descriptor marking, or the `execve` reported;
/// nothing was started then.
#[cfg(target_os = "linux")]
pub(super) fn spawn(
    program: &Path,
    args: &[&OsStr],
    directory: Option<&Path>,
    inherited: &Environment,
    env: &[(&str, &str)],
    child_end: &OwnedFd,
) -> io::Result<u32> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let socket = child_end.as_raw_fd();
    let blocked = starting_mask();
    let mut command = Command::new(program);

    command
        .args(args)
        .stdin(Stdio::null())
        .env_clear()
        .envs(inherited.iter().map(|(key, value)| (key, value)))
        .envs(env.iter().copied())
        .env(CHILD_SOCKET_ENV, child_descriptor(child_end).to_string());
    if let Some(directory) = directory {
        command.current_dir(directory);
    }
    if program == Path::new(OwnProgram::PATH)
        && let Some(name) = std::env::args_os().next()
    {
        command.arg0(name);
    }

    // SAFETY: the closure runs in the forked child before `execve`, and makes only
    // async-signal-safe system calls: it allocates nothing and takes no lock.
    unsafe {
        command.pre_exec(move || {
            if libc::sigprocmask(libc::SIG_SETMASK, &raw const blocked, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            keep_only(socket)
        });
    }

    command.spawn().map(|child| child.id())
}

/// In a forked child: marks every descriptor from 3 up `CLOEXEC`, then clears the
/// flag on `socket`, so the `execve` that follows keeps the standard streams and
/// `socket` alone. Async-signal-safe.
#[cfg(target_os = "linux")]
fn keep_only(socket: RawFd) -> io::Result<()> {
    let first: libc::c_uint = 3;

    // SAFETY: `close_range` takes plain integers; with `CLOSE_RANGE_CLOEXEC` it only
    // sets a flag on each open descriptor in the range.
    let marked = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            first,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };

    if marked < 0 {
        mark_each_cloexec();
    }

    // SAFETY: `F_SETFD` with 0 only clears `socket`'s `CLOEXEC` flag.
    if unsafe { libc::fcntl(socket, libc::F_SETFD, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// `close_range`'s `CLOEXEC` mode one descriptor at a time, for a kernel older
/// than 5.11: every open descriptor from 3 below the open-files limit.
#[cfg(target_os = "linux")]
fn mark_each_cloexec() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };

    // SAFETY: `limit` is a valid out pointer for the call.
    let ceiling = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0 {
        limit.rlim_cur.min(1 << 20)
    } else {
        1 << 20
    };

    for fd in 3..ceiling {
        let Ok(fd) = RawFd::try_from(fd) else {
            break;
        };

        // SAFETY: `F_GETFD` and `F_SETFD` only read and set a descriptor's flags;
        // a closed descriptor fails the first call and is skipped.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);

            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

/// Takes ownership of the descriptor the parent named, after checking it is an open
/// socket, and closes it in every program this process starts. An `opcache.preload`
/// script can start one before the child's own PHP runs.
pub(super) fn inherited_socket(named: Option<&OsStr>) -> Result<OwnedFd, ChildBootError> {
    let raw = named
        .and_then(|value| value.to_str())
        .and_then(|value| value.parse::<RawFd>().ok())
        .filter(|fd| *fd > 2)
        .ok_or_else(|| {
            ChildBootError::Descriptor(format!("{CHILD_SOCKET_ENV} is not a descriptor"))
        })?;

    // SAFETY: an all-zero `stat` is a valid value for `fstat` to fill.
    let mut status: libc::stat = unsafe { std::mem::zeroed() };

    // SAFETY: `fstat` only reads `raw`'s metadata into `status`, a valid out pointer.
    if unsafe { libc::fstat(raw, &raw mut status) } < 0 {
        return Err(ChildBootError::Descriptor(
            io::Error::last_os_error().to_string(),
        ));
    }

    if status.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(ChildBootError::Descriptor("not a socket".to_string()));
    }

    // SAFETY: `raw` is an open socket (checked above) and is the one descriptor the
    // parent passed this process; nothing else in this new process has
    // claimed it, so this is its only owner.
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    set_cloexec(&socket).map_err(ChildBootError::Descriptor)?;

    Ok(socket)
}

/// Reads the preamble off `fd` within [`PREAMBLE_TIMEOUT`].
///
/// The wait is a `poll` before each read rather than a socket receive timeout,
/// because setting a socket option fails once the parent closed its end, and a
/// child must still read what the parent wrote before closing.
pub(super) fn consume_preamble(fd: OwnedFd) -> Result<(OwnedFd, Preamble), ChildBootError> {
    let mut reader = DeadlineReader {
        fd: &fd,
        deadline: Instant::now() + PREAMBLE_TIMEOUT,
    };
    let preamble = read_preamble(&mut reader).map_err(ChildBootError::Preamble)?;

    Ok((fd, preamble))
}

/// Reads from a descriptor, failing with `TimedOut` once `deadline` passes.
struct DeadlineReader<'fd> {
    fd: &'fd OwnedFd,
    deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());

            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }

            let mut ready = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let millis =
                libc::c_int::try_from(remaining.as_millis().max(1)).unwrap_or(libc::c_int::MAX);

            // SAFETY: `ready` is one valid pollfd for the call's duration.
            let polled = unsafe { libc::poll(&raw mut ready, 1, millis) };

            if polled < 0 {
                let error = io::Error::last_os_error();

                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }

                return Err(error);
            }

            if polled == 0 {
                continue;
            }

            // SAFETY: the descriptor is owned by the caller for this call, and
            // `buffer` is valid for `buffer.len()` bytes.
            let read = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };

            if read < 0 {
                let error = io::Error::last_os_error();

                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }

                return Err(error);
            }

            return Ok(read as usize);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};

    use super::*;

    /// The descriptors above stderr that `pid` holds open.
    #[cfg(target_os = "macos")]
    fn open_descriptors(pid: u32) -> Vec<RawFd> {
        let mut entries = vec![
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0,
            };
            1024
        ];
        let capacity = libc::c_int::try_from(entries.len() * size_of::<libc::proc_fdinfo>())
            .expect("small buffer");

        // SAFETY: `entries` is a writable buffer of `capacity` bytes for the call.
        let filled = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDLISTFDS,
                0,
                entries.as_mut_ptr().cast(),
                capacity,
            )
        };

        assert!(filled > 0, "proc_pidinfo: {}", io::Error::last_os_error());

        entries
            .iter()
            .take(filled as usize / size_of::<libc::proc_fdinfo>())
            .map(|entry| entry.proc_fd)
            .filter(|fd| *fd > 2)
            .collect()
    }

    /// The descriptors above stderr that `pid` holds open.
    #[cfg(target_os = "linux")]
    fn open_descriptors(pid: u32) -> Vec<RawFd> {
        let mut descriptors: Vec<RawFd> = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .expect("the child's descriptor table")
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter(|fd| *fd > 2)
            .collect();

        descriptors.sort_unstable();
        descriptors
    }

    /// Opens sockets without `CLOEXEC` on another thread until `stop` is set,
    /// keeping the newest 32 open.
    fn churn(stop: Arc<AtomicBool>) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut open = VecDeque::new();

            while !stop.load(Ordering::Relaxed) {
                // SAFETY: `socket` takes plain integers and returns a new descriptor.
                let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };

                if fd >= 0 {
                    // SAFETY: `fd` was just opened here and is owned by nothing else.
                    open.push_back(unsafe { OwnedFd::from_raw_fd(fd) });
                }

                if open.len() > 32 {
                    open.pop_front();
                }
            }
        })
    }

    /// A child sees its socket and nothing else above stderr, even while another
    /// thread opens inheritable sockets during every spawn.
    #[test]
    fn a_child_inherits_only_its_socket() {
        let stop = Arc::new(AtomicBool::new(false));
        let churning = churn(Arc::clone(&stop));
        let mut stray = None;

        for _ in 0..100 {
            let (_parent_end, child_end) = socketpair(
                AddressFamily::Unix,
                SockType::Stream,
                None,
                SockFlag::empty(),
            )
            .expect("socketpair");
            let expected = vec![child_descriptor(&child_end)];
            let pid = spawn(
                Path::new("/bin/sleep"),
                &[OsStr::new("30")],
                None,
                &std::env::vars_os().collect(),
                &[],
                &child_end,
            )
            .expect("spawn");
            // The dynamic loader holds its own descriptors (ld.so.cache, libc.so.6) for a
            // moment after the execve the spawn waited for; inherited ones never go away.
            let deadline = Instant::now() + std::time::Duration::from_secs(20);
            let mut open = open_descriptors(pid);

            while open != expected && Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(2));
                open = open_descriptors(pid);
            }

            // SAFETY: `pid` is this test's own child; it is killed and reaped once.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
                libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0);
            }

            if open != expected {
                stray = Some(open);
                break;
            }
        }

        stop.store(true, Ordering::Relaxed);
        churning.join().expect("churn thread");

        assert_eq!(stray, None, "a child held more than its socket");
    }
}
