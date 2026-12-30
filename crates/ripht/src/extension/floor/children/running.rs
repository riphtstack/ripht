//! Process table and watchdog for PHP children spawned by `ripht_process_run`,
//! backing `ripht_process_kill`, `ripht_process_reap`, and
//! `ripht_process_hard_exit`.
//!
//! On Linux, managed children are tracked through kernel `pidfd` descriptors
//! when available; on Windows, through owned process `HANDLE`s; on macOS and
//! older Linux kernels, through `waitid(..., WNOWAIT)` followed by a locked
//! `waitpid(..., WNOHANG)`. Each child must have a single reaper so PID reuse
//! can never redirect a kill signal to an unrelated process.
//!
//! Only PIDs spawned by `ripht_process_run` are accepted. The most recent
//! [`REAPED_HISTORY`] reaped PIDs treat duplicate kills or reaps as no-ops; any
//! unknown or evicted PID returns [`UNKNOWN_PROCESS`].

use ripht_php_sapi::ExecutionControl;
use std::collections::{BTreeMap, VecDeque};
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::super::reactor::Reactor;

/// The refusal for a pid this process did not spawn, or reaped too long ago to
/// remember.
pub(crate) const UNKNOWN_PROCESS: &str = "unknown_process";

/// How many reaped pids the table remembers.
const REAPED_HISTORY: usize = 1024;

/// The exit code a Windows child ended by [`kill`] reports.
#[cfg(windows)]
const TERMINATED_STATUS: u32 = 1;

/// How long a Windows [`kill`] waits for a child that was already exiting.
#[cfg(windows)]
const EXITING_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

/// The exit status a hard exit leaves where it cannot leave a signal: 128 plus
/// `SIGKILL`'s number, the status a shell reports for a SIGKILLed process.
const HARD_EXIT_STATUS: u8 = 137;

/// One spawned child.
#[derive(Debug, PartialEq, Eq)]
enum Record {
    /// Spawned and not yet reaped. On Windows its process handle is in
    /// [`Table::processes`] under the same pid.
    Live,
    /// Reaped; its pid may already belong to another process.
    Reaped,
}

struct Task {
    control: Option<Weak<ExecutionControl>>,
    deadline: Option<Instant>,
    timed_out: bool,
}

#[derive(Default)]
struct Table {
    tasks: BTreeMap<u32, Task>,
    /// Wakes the watchdog when a task changes.
    changed: Arc<Condvar>,
    watching: bool,
    records: BTreeMap<u32, Record>,
    reaped: VecDeque<u32>,
    /// The process handle of every `Live` Windows child. A reap waits on a clone
    /// of the `Arc` without the table lock; the handle closes when the reap that
    /// marks the child `Reaped` drops the last clone.
    #[cfg(windows)]
    processes: BTreeMap<u32, Arc<OwnedHandle>>,
    #[cfg(target_os = "linux")]
    processes: BTreeMap<u32, Arc<OwnedFd>>,
}

impl Table {
    fn record(&mut self, pid: u32) {
        if self.tasks.remove(&pid).is_some() {
            self.changed.notify_one();
        }
        self.records.insert(pid, Record::Live);
    }

    fn mark_reaped(&mut self, pid: u32) {
        if self.tasks.remove(&pid).is_some() {
            self.changed.notify_one();
        }
        self.records.insert(pid, Record::Reaped);
        #[cfg(any(windows, target_os = "linux"))]
        self.processes.remove(&pid);
        self.reaped.push_back(pid);

        while self.reaped.len() > REAPED_HISTORY {
            let Some(oldest) = self.reaped.pop_front() else {
                break;
            };

            // A pid reused by a newer spawn is `Live` again and stays; one reaped
            // again later is still in the history and stays too.
            if self.records.get(&oldest) == Some(&Record::Reaped) && !self.reaped.contains(&oldest)
            {
                self.records.remove(&oldest);
            }
        }
    }
}

/// The children a process spawned, with its id: it mirrors the operating system's one
/// child table per process.
static TABLE: Mutex<Option<(u32, &'static Mutex<Table>)>> = Mutex::new(None);

/// The children this process spawned. A copy of it that `pcntl_fork` made starts with
/// a new table: the one it inherited names its parent's children, and can be locked by
/// a thread the copy does not have.
fn table() -> MutexGuard<'static, Table> {
    let process = std::process::id();
    let mut current = TABLE.lock().unwrap_or_else(PoisonError::into_inner);
    let table = match *current {
        Some((owner, table)) if owner == process => table,
        _ => current.insert((process, Box::leak(Box::default()))).1,
    };
    drop(current);

    table.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Task {
    fn remaining(&self, now: Instant) -> Option<Duration> {
        let deadline = self.deadline.map(|at| at.saturating_duration_since(now));
        let Some(handle) = &self.control else {
            return deadline;
        };
        let Some(control) = handle.upgrade() else {
            return Some(Duration::ZERO);
        };
        if control.is_client_closed() || control.is_canceled() || control.expire_if_past(now) {
            return Some(Duration::ZERO);
        }
        // A closed client must interrupt even a blocking read on the child socket.
        let interval = Duration::from_millis(20);
        Some(deadline.map_or(interval, |remaining| remaining.min(interval)))
    }
}

/// How many tracked children still run. One that ended does not count, even
/// before PHP reaps it.
pub(super) fn active() -> usize {
    let table = table();

    table
        .tasks
        .keys()
        .filter(|pid| !has_ended(&table, **pid))
        .count()
}

/// Whether the tracked child `pid` has ended. Its status stays for the reap.
#[cfg(unix)]
fn has_ended(_table: &Table, pid: u32) -> bool {
    pid_t(i64::from(pid)).is_ok_and(|raw| {
        // An error means a reaper outside the table took the child.
        wait_child_nowait(raw, libc::WNOHANG).unwrap_or(true)
    })
}

/// Whether the tracked child `pid` has ended. Its exit code stays for the reap.
#[cfg(windows)]
fn has_ended(table: &Table, pid: u32) -> bool {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    table.processes.get(&pid).is_some_and(|process| {
        // SAFETY: the table keeps this process handle open for the call, and a
        // zero timeout never blocks.
        unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    })
}

pub(super) fn track(
    pid: u32,
    deadline: Option<Instant>,
    control: Option<Weak<ExecutionControl>>,
) -> Result<(), String> {
    let mut table = table();
    if (deadline.is_some() || control.is_some()) && !table.watching {
        super::super::sys::spawn_masked(
            std::thread::Builder::new().name("ripht-child-deadlines".into()),
            expire,
        )
        .map_err(|error| format!("watchdog: {error}"))?;
        table.watching = true;
    }
    table.tasks.insert(
        pid,
        Task {
            control,
            deadline,
            timed_out: false,
        },
    );
    table.changed.notify_one();
    Ok(())
}

// No pid survives a wait. Reaping, choosing an expired lease and signaling it
// all use the same lock, so an expired lease can never target a reused pid.
fn expire() {
    let mut table = table();
    let changed = Arc::clone(&table.changed);
    loop {
        let now = Instant::now();
        let Some((remaining, pid)) = table
            .tasks
            .iter()
            .filter_map(|(&pid, task)| task.remaining(now).map(|delay| (delay, pid)))
            .min()
        else {
            table.watching = false;
            return;
        };
        if !remaining.is_zero() {
            table = changed
                .wait_timeout(table, remaining)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            continue;
        }
        let sent = !has_ended(&table, pid) && signal(&table, i64::from(pid)) == Ok(Kill::Sent);
        if let Some(task) = table.tasks.get_mut(&pid) {
            task.timed_out = sent
                && (task.deadline.is_some_and(|at| at <= now)
                    || task
                        .control
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .is_some_and(|control| control.is_deadline_exceeded()));
            task.deadline = None;
            task.control = None;
        }
    }
}

/// Waits up to `bound` for a child to end by itself.
#[cfg(feature = "serve")]
pub(super) fn wait_for_end(pid: u32, bound: Duration) {
    let deadline = Instant::now() + bound;

    while !has_ended(&table(), pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(crate) fn end_request() {
    let pids = table().tasks.keys().copied().collect::<Vec<_>>();
    for pid in &pids {
        let _ = kill(i64::from(*pid));
    }
    for pid in pids {
        let _ = reap(i64::from(pid));
    }
}

/// What a kill did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kill {
    /// `SIGKILL` went to the pid, or `TerminateProcess` to its handle.
    Sent,
    /// The pid was already reaped here; nothing was sent.
    AlreadyReaped,
}

/// What a reap observed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    /// The deadline expired while this task was running.
    TimedOut,
    /// The child called `exit` with this status. A Windows child always reports
    /// its exit code here, including [`TERMINATED_STATUS`] after a [`kill`].
    Exited(i32),
    /// The child was ended by this signal.
    #[cfg_attr(windows, expect(dead_code, reason = "Windows has no signals"))]
    Signaled(i32),
    /// The child was reaped before this call, here or by a reaper outside this
    /// table, so its status is gone.
    Unobserved,
}

/// Records a child [`super::spawn_child`] just spawned. A pid reaped
/// earlier and now reused by this spawn becomes `Live` again.
#[cfg(unix)]
pub(crate) fn record(pid: u32, _managed: bool) {
    let mut table = table();
    table.record(pid);
    #[cfg(target_os = "linux")]
    table.processes.remove(&pid);
    #[cfg(target_os = "linux")]
    if _managed {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        if let Ok(raw) = i32::try_from(pid)
            && let Some(id) = Pid::from_raw(raw)
            && let Ok(fd) = pidfd_open(id, PidfdFlags::empty())
        {
            table.processes.insert(pid, Arc::new(fd));
        }
    }
}

pub(crate) fn kill(pid: i64) -> Result<Kill, String> {
    let mut table = table();
    let result = signal(&table, pid)?;
    if let Ok(key) = u32::try_from(pid)
        && let Some(task) = table.tasks.get_mut(&key)
    {
        task.deadline = None;
        task.control = None;
        table.changed.notify_one();
    }
    Ok(result)
}

/// Sends `SIGKILL` to `pid` when it is a live child of this table.
///
/// # Errors
///
/// [`UNKNOWN_PROCESS`] for a pid the table does not hold, or `kill: <os error>`.
#[cfg(unix)]
fn signal(table: &Table, pid: i64) -> Result<Kill, String> {
    match u32::try_from(pid)
        .ok()
        .and_then(|pid| table.records.get(&pid))
    {
        None => Err(UNKNOWN_PROCESS.to_string()),
        Some(Record::Reaped) => Ok(Kill::AlreadyReaped),
        Some(Record::Live) => {
            let raw = pid_t(pid)?;

            #[cfg(target_os = "linux")]
            if let Some(handle) = table.processes.get(&raw.unsigned_abs()) {
                use rustix::process::{Signal, pidfd_send_signal};
                return match pidfd_send_signal(handle.as_ref(), Signal::KILL) {
                    Ok(()) => Ok(Kill::Sent),
                    Err(rustix::io::Errno::SRCH) => Ok(Kill::AlreadyReaped),
                    Err(error) => Err(format!("kill: {error}")),
                };
            }

            // Without a process handle, reject an already collected child and
            // keep exclusive ownership of the wait until the signal is sent.
            if let Err(error) = wait_child_nowait(raw, libc::WNOHANG) {
                return match error.raw_os_error() {
                    Some(libc::ECHILD) => Ok(Kill::AlreadyReaped),
                    _ => Err(format!("kill: {error}")),
                };
            }
            // SAFETY: the positive pid names a single child under the table lock.
            if unsafe { libc::kill(raw, libc::SIGKILL) } < 0 {
                return Err(format!("kill: {}", io::Error::last_os_error()));
            }

            Ok(Kill::Sent)
        }
    }
}

/// Waits for the live child `pid` to end and reaps it.
///
/// # Errors
///
/// [`UNKNOWN_PROCESS`] for a pid the table does not hold, without waiting, or
/// `reap: <os error>`.
#[cfg(unix)]
pub(crate) fn reap(pid: i64) -> Result<Exit, String> {
    #[cfg(target_os = "linux")]
    if let Ok(key) = u32::try_from(pid) {
        let handle = table().processes.get(&key).cloned();
        if let Some(fd) = handle
            && let Some(exit) = reap_fd(key, &fd)?
        {
            return Ok(exit);
        }
    }
    let live = u32::try_from(pid).ok().and_then(|pid| {
        table()
            .records
            .get(&pid)
            .map(|record| *record == Record::Live)
    });

    match live {
        None => return Err(UNKNOWN_PROCESS.to_string()),
        Some(false) => return Ok(Exit::Unobserved),
        Some(true) => {}
    }

    let raw = pid_t(pid)?;

    // Wait without the lock, so a kill from another thread can end the child.
    if let Err(error) = wait_until_waitable(raw)
        && error.raw_os_error() != Some(libc::ECHILD)
    {
        return Err(format!("reap: {error}"));
    }

    let mut table = table();
    let key = raw.unsigned_abs();

    if table.records.get(&key) != Some(&Record::Live) {
        return Ok(Exit::Unobserved);
    }

    let exit = loop {
        let mut status = 0;

        // SAFETY: `status` is a valid out pointer for the call. `raw` is positive,
        // so this waits on exactly that child, and `WNOHANG` keeps it from blocking
        // while the table lock is held.
        let reaped = unsafe { libc::waitpid(raw, &raw mut status, libc::WNOHANG) };

        if reaped == raw {
            break decode(status);
        }

        if reaped == 0 {
            return Err("reap: child still running after its wait".to_string());
        }

        let error = io::Error::last_os_error();

        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => break Exit::Unobserved,
            _ => return Err(format!("reap: {error}")),
        }
    };

    let timeout = table.tasks.get(&key).is_some_and(|task| task.timed_out)
        && exit == Exit::Signaled(libc::SIGKILL);
    table.mark_reaped(key);

    Ok(if timeout { Exit::TimedOut } else { exit })
}

/// Wait by kernel process identity. Kernels without P_PIDFD use the Unix wait.
#[cfg(target_os = "linux")]
fn reap_fd(key: u32, fd: &Arc<OwnedFd>) -> Result<Option<Exit>, String> {
    use rustix::io::Errno;
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    use std::os::fd::AsFd;
    let exit = loop {
        match waitid(WaitId::PidFd(fd.as_fd()), WaitIdOptions::EXITED) {
            Ok(Some(status)) => {
                if let Some(code) = status.exit_status() {
                    break Exit::Exited(code);
                }
                break status
                    .terminating_signal()
                    .map_or(Exit::Unobserved, Exit::Signaled);
            }
            Ok(None) | Err(Errno::INTR) => continue,
            Err(Errno::CHILD) => break Exit::Unobserved,
            Err(Errno::INVAL) => return Ok(None),
            Err(error) => return Err(format!("reap: {error}")),
        }
    };
    let mut table = table();
    if !table
        .processes
        .get(&key)
        .is_some_and(|current| Arc::ptr_eq(current, fd))
    {
        return Ok(Some(Exit::Unobserved));
    }
    let timeout = table.tasks.get(&key).is_some_and(|task| task.timed_out)
        && exit == Exit::Signaled(libc::SIGKILL);
    table.mark_reaped(key);
    Ok(Some(if timeout { Exit::TimedOut } else { exit }))
}

/// Blocks until the child `pid` has ended, leaving it waitable.
#[cfg(unix)]
fn wait_until_waitable(pid: libc::pid_t) -> io::Result<()> {
    while !wait_child_nowait(pid, 0)? {
        std::thread::sleep(Duration::from_millis(20));
    }

    Ok(())
}

/// Whether the child `pid` has ended, leaving it waitable. Without `WNOHANG` in
/// `options` this blocks until it has; macOS also returns for a stopped child.
#[cfg(unix)]
fn wait_child_nowait(pid: libc::pid_t, options: libc::c_int) -> io::Result<bool> {
    let id = pid.unsigned_abs();

    loop {
        // SAFETY: an all-zero `siginfo_t` is a valid value for `waitid` to fill.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };

        // SAFETY: `info` is a valid out pointer for the call. `P_PID` waits on
        // exactly the child `id`, and `WNOWAIT` leaves it unreaped.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT | options,
            )
        };

        if waited == 0 {
            // `WNOHANG` leaves the signal number zero for a child that still runs.
            return Ok(info.si_signo != 0 && info.si_code != libc::CLD_STOPPED);
        }

        let error = io::Error::last_os_error();

        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

#[cfg(unix)]
fn decode(status: libc::c_int) -> Exit {
    if libc::WIFSIGNALED(status) {
        Exit::Signaled(libc::WTERMSIG(status))
    } else {
        Exit::Exited(libc::WEXITSTATUS(status))
    }
}

/// A positive pid as `pid_t`. Zero and negative values name groups, so they are
/// refused before any call.
#[cfg(unix)]
fn pid_t(pid: i64) -> Result<libc::pid_t, String> {
    libc::pid_t::try_from(pid)
        .ok()
        .filter(|raw| *raw > 0)
        .ok_or_else(|| UNKNOWN_PROCESS.to_string())
}

/// Records a child [`super::spawn_child`] just spawned, with the process
/// handle its kill and reap go through. A pid reaped earlier and now reused by
/// this spawn becomes `Live` again.
#[cfg(windows)]
pub(crate) fn record(pid: u32, process: OwnedHandle) {
    let mut table = table();

    table.record(pid);
    table.processes.insert(pid, Arc::new(process));
}

/// The pid as a table key, with its record and, while it is `Live`, its process
/// handle.
#[cfg(windows)]
fn lookup(table: &Table, pid: i64) -> Option<(u32, Option<Arc<OwnedHandle>>)> {
    let key = u32::try_from(pid).ok()?;

    match table.records.get(&key)? {
        Record::Live => Some((key, table.processes.get(&key).cloned())),
        Record::Reaped => Some((key, None)),
    }
}

/// Ends the live child `pid` through its process handle with
/// `TerminateProcess(handle, 1)`.
///
/// The open handle keeps the pid from being reused. A child that is
/// already exiting refuses termination with `ERROR_ACCESS_DENIED`; the kill then
/// waits up to [`EXITING_BOUND`] for it to end, and reports it sent.
///
/// # Errors
///
/// [`UNKNOWN_PROCESS`] for a pid the table does not hold, or `kill: <os error>`.
#[cfg(windows)]
fn signal(table: &Table, pid: i64) -> Result<Kill, String> {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

    let Some((_, live)) = lookup(table, pid) else {
        return Err(UNKNOWN_PROCESS.to_string());
    };
    let Some(process) = live else {
        return Ok(Kill::AlreadyReaped);
    };

    // SAFETY: `process` is an open process handle, kept open by the `Arc` clone
    // for the call; `TerminateProcess` names exactly that process.
    if unsafe { TerminateProcess(process.as_raw_handle(), TERMINATED_STATUS) } != 0 {
        return Ok(Kill::Sent);
    }

    let error = io::Error::last_os_error();
    let bound = u32::try_from(EXITING_BOUND.as_millis()).unwrap_or(u32::MAX);

    // SAFETY: as above; the wait is bounded.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), bound) } == WAIT_OBJECT_0 {
        return Ok(Kill::Sent);
    }

    Err(format!("kill: {error}"))
}

/// Waits for the live child `pid` to end and reaps it: its exit code is read after
/// the wait, and its process handle is closed.
///
/// # Errors
///
/// [`UNKNOWN_PROCESS`] for a pid the table does not hold, without waiting, or
/// `reap: <os error>`.
#[cfg(windows)]
pub(crate) fn reap(pid: i64) -> Result<Exit, String> {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };

    let (key, process) = {
        let table = table();

        match lookup(&table, pid) {
            None => return Err(UNKNOWN_PROCESS.to_string()),
            Some((_, None)) => return Ok(Exit::Unobserved),
            Some((key, Some(process))) => (key, process),
        }
    };

    // Wait without the lock, so a kill from another thread can end the child.
    // SAFETY: `process` is an open process handle; the `Arc` clone keeps it open
    // for the whole wait.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(format!("reap: {}", io::Error::last_os_error()));
    }

    let mut table = table();

    if table.records.get(&key) != Some(&Record::Live) {
        return Ok(Exit::Unobserved);
    }

    let mut code = 0_u32;

    // SAFETY: `process` is open and has ended, so the code read is final rather
    // than `STILL_ACTIVE`; `code` is a valid out pointer for the call.
    if unsafe { GetExitCodeProcess(process.as_raw_handle(), &raw mut code) } == 0 {
        return Err(format!("reap: {}", io::Error::last_os_error()));
    }

    let timeout =
        table.tasks.get(&key).is_some_and(|task| task.timed_out) && code == TERMINATED_STATUS;
    table.mark_reaped(key);

    Ok(if timeout {
        Exit::TimedOut
    } else {
        Exit::Exited(code.cast_signed())
    })
}

/// Ends this process at once, without engine teardown, destructors, or exit
/// handlers: `SIGKILL` to itself, as a parent's kill would.
#[cfg(unix)]
pub(crate) fn hard_exit(_reactor: &Reactor) -> ! {
    // SAFETY: `kill` and `getpid` take and return plain integers. A process that
    // signals itself has an unblocked signal delivered before `kill` returns, and
    // `SIGKILL` cannot be blocked or caught.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGKILL);
    }

    // SAFETY: `_exit` ends the process without running exit handlers. It is
    // reached only if the self-kill did not end the process.
    unsafe { libc::_exit(libc::c_int::from(HARD_EXIT_STATUS)) }
}

/// Ends this process at once, without engine teardown, destructors, or DLL
/// detach: `TerminateProcess` on itself, as a parent's kill would.
///
/// The floor's handles are closed and its standard-stream relays drained first
/// ([`Reactor::reset`]). A terminated Windows process resets every socket it still
/// holds, so its peer reads `10054` and loses whatever it had not read yet, such
/// as a reply written just before this call; a socket closed beforehand ends with
/// its data and a FIN, as a Unix socket does when `SIGKILL` closes it.
#[cfg(windows)]
pub(crate) fn hard_exit(reactor: &Reactor) -> ! {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

    reactor.reset();

    // SAFETY: `GetCurrentProcess` returns a pseudo-handle that is always valid for
    // this process, and `TerminateProcess` on it does not return on success.
    unsafe {
        TerminateProcess(GetCurrentProcess(), u32::from(HARD_EXIT_STATUS));
    }

    // Reached only if `TerminateProcess` failed; parking keeps PHP from running on.
    loop {
        std::thread::park();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::extension::floor::test_globals;

    /// Spawns `program` and returns its pid.
    fn spawn(program: &str, args: &[&str]) -> u32 {
        Command::new(program)
            .args(args)
            .spawn()
            .expect("spawn")
            .id()
    }

    fn owned_sleeper() -> i64 {
        let pid = spawn("sleep", &["30"]);

        record(pid, true);

        i64::from(pid)
    }

    fn is_reaped(pid: i64) -> bool {
        table().records.get(&(pid as u32)) == Some(&Record::Reaped)
    }

    /// Reaps `pid` without blocking: its pid when it was waitable, 0 while it runs,
    /// -1 when it is not this process's child.
    fn try_reap(pid: u32) -> libc::pid_t {
        let mut status = 0;

        // SAFETY: `status` is a valid out pointer and `pid` names one child.
        unsafe { libc::waitpid(pid as libc::pid_t, &raw mut status, libc::WNOHANG) }
    }

    #[test]
    fn a_killed_child_is_reaped_with_sigkill() {
        let _globals = test_globals();
        let pid = owned_sleeper();

        assert_eq!(kill(pid), Ok(Kill::Sent));
        assert_eq!(reap(pid), Ok(Exit::Signaled(libc::SIGKILL)));
        assert!(is_reaped(pid));

        // SAFETY: signal 0 only probes whether the pid exists.
        let probe = unsafe { libc::kill(pid as libc::pid_t, 0) };

        assert_eq!(probe, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn a_child_that_exits_is_reaped_with_its_status() {
        let _globals = test_globals();
        let pid = spawn("sh", &["-c", "exit 7"]);

        record(pid, true);

        assert_eq!(reap(i64::from(pid)), Ok(Exit::Exited(7)));
    }

    #[test]
    fn a_stopped_child_is_active_and_reaped_only_once_it_exits() {
        let _globals = test_globals();
        let before = active();
        let pid = spawn("sh", &["-c", "kill -STOP $$; exit 7"]);
        // SAFETY: an all-zero `siginfo_t` is a valid value for `waitid` to fill.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };

        record(pid, true);
        track(pid, None, None).expect("stopping child");
        // SAFETY: `info` is a valid out pointer, and `WNOWAIT` leaves the child as it is.
        let stopped = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &raw mut info,
                libc::WSTOPPED | libc::WNOWAIT,
            )
        };

        assert_eq!(stopped, 0);
        assert_eq!(active(), before + 1);

        let resumer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));

            // SAFETY: the child is not reaped before it resumes.
            unsafe { libc::kill(pid.cast_signed(), libc::SIGCONT) }
        });

        assert_eq!(reap(i64::from(pid)), Ok(Exit::Exited(7)));
        assert_eq!(resumer.join().expect("resumer"), 0);
        assert_eq!(active(), before);
    }

    /// A reap waits on its own pid only: an unrelated child that exited first is
    /// left waitable, and a reap naming that child is refused without a wait.
    #[test]
    fn a_reap_never_takes_a_child_it_does_not_own() {
        let _globals = test_globals();
        let unrelated = spawn("true", &[]);

        wait_until_waitable(unrelated as libc::pid_t).expect("unrelated child ends");

        let owned = owned_sleeper();

        assert_eq!(kill(owned), Ok(Kill::Sent));
        assert_eq!(reap(owned), Ok(Exit::Signaled(libc::SIGKILL)));
        assert_eq!(reap(i64::from(unrelated)), Err(UNKNOWN_PROCESS.to_string()));
        assert_eq!(kill(i64::from(unrelated)), Err(UNKNOWN_PROCESS.to_string()));
        assert_eq!(try_reap(unrelated), unrelated as libc::pid_t);
    }

    /// After a reap the pid may belong to another process, so a kill naming it
    /// sends nothing: the record returns before any syscall.
    #[test]
    fn a_kill_after_the_reap_sends_nothing() {
        let _globals = test_globals();
        let pid = owned_sleeper();

        assert_eq!(kill(pid), Ok(Kill::Sent));
        assert_eq!(reap(pid), Ok(Exit::Signaled(libc::SIGKILL)));
        assert_eq!(kill(pid), Ok(Kill::AlreadyReaped));
        assert_eq!(reap(pid), Ok(Exit::Unobserved));
        assert!(is_reaped(pid));
    }

    #[test]
    fn a_disconnect_ends_a_child_without_a_task_deadline() {
        let _globals = test_globals();
        let pid = owned_sleeper();
        let control = std::sync::Arc::new(ExecutionControl::default());
        track(
            u32::try_from(pid).expect("child pid"),
            None,
            Some(std::sync::Arc::downgrade(&control)),
        )
        .expect("client");
        control.mark_client_closed();
        assert_eq!(reap(pid), Ok(Exit::Signaled(libc::SIGKILL)));
    }

    #[test]
    fn manual_kill_cancels_a_pending_deadline() {
        let _globals = test_globals();
        let pid = owned_sleeper();
        let until = Instant::now() + Duration::from_secs(60);
        let key = u32::try_from(pid).expect("child pid");
        track(key, Some(until), None).expect("deadline");
        assert_eq!(kill(pid), Ok(Kill::Sent));
        assert!(table().tasks[&key].deadline.is_none());
        assert_eq!(reap(pid), Ok(Exit::Signaled(libc::SIGKILL)));
    }

    #[test]
    fn pids_that_name_groups_are_refused() {
        let _globals = test_globals();

        for pid in [0, -1, -2, i64::MAX] {
            assert_eq!(kill(pid), Err(UNKNOWN_PROCESS.to_string()));
            assert_eq!(reap(pid), Err(UNKNOWN_PROCESS.to_string()));
        }
    }

    /// A child reaped outside the table reports `Unobserved` and is marked
    /// reaped, so no later kill can reach its reused pid.
    #[test]
    fn a_child_reaped_elsewhere_is_unobserved() {
        let _globals = test_globals();
        let pid = spawn("true", &[]);

        record(pid, true);
        track(pid, None, None).expect("lease");
        wait_until_waitable(pid as libc::pid_t).expect("child ends");
        assert_eq!(try_reap(pid), pid as libc::pid_t);
        assert_eq!(kill(i64::from(pid)), Ok(Kill::AlreadyReaped));
        assert_eq!(reap(i64::from(pid)), Ok(Exit::Unobserved));
        assert_eq!(kill(i64::from(pid)), Ok(Kill::AlreadyReaped));
    }

    #[test]
    fn a_child_that_ended_is_not_active_before_it_is_reaped() {
        let _globals = test_globals();
        let running = owned_sleeper();
        let ended = spawn("true", &[]);
        let before = active();

        track(u32::try_from(running).expect("child pid"), None, None).expect("running child");
        record(ended, true);
        track(ended, None, None).expect("ended child");
        wait_until_waitable(ended as libc::pid_t).expect("child ends");

        assert_eq!(active(), before + 1);
        assert_eq!(reap(i64::from(ended)), Ok(Exit::Exited(0)));
        assert_eq!(active(), before + 1);
        assert_eq!(kill(running), Ok(Kill::Sent));
        assert_eq!(reap(running), Ok(Exit::Signaled(libc::SIGKILL)));
        assert_eq!(active(), before);
    }

    #[test]
    fn a_reused_pid_has_no_previous_lease() {
        let _globals = test_globals();
        let pid = spawn("true", &[]);
        record(pid, true);
        track(pid, None, None).expect("lease");
        record(pid, true);
        assert!(!table().tasks.contains_key(&pid));
        assert_eq!(reap(i64::from(pid)), Ok(Exit::Exited(0)));
    }

    /// The history is bounded: the oldest reaped pids are forgotten, and a pid
    /// reused by a newer spawn stays live.
    #[test]
    fn the_reaped_history_is_bounded() {
        let mut table = Table::default();
        let last = u32::try_from(REAPED_HISTORY).expect("small") + 1;

        table.records.insert(1, Record::Live);
        table.tasks.insert(
            1,
            Task {
                control: None,
                deadline: Some(Instant::now()),
                timed_out: false,
            },
        );
        table.mark_reaped(1);
        table.records.insert(1, Record::Live);
        assert!(!table.tasks.contains_key(&1));

        for pid in 2..=last {
            table.mark_reaped(pid);
        }

        assert_eq!(table.records.get(&1), Some(&Record::Live));
        assert_eq!(table.records.get(&2), Some(&Record::Reaped));

        table.mark_reaped(last + 1);

        assert_eq!(table.records.get(&2), None);
        assert_eq!(table.reaped.len(), REAPED_HISTORY);
    }

    /// A blocking reap of a live child returns once another thread kills it.
    #[test]
    fn a_reap_waits_without_holding_the_table() {
        let _globals = test_globals();
        let pid = owned_sleeper();
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            kill(pid)
        });
        let started = Instant::now();

        assert_eq!(reap(pid), Ok(Exit::Signaled(libc::SIGKILL)));
        assert_eq!(killer.join().expect("killer"), Ok(Kill::Sent));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_hard_exit_ends_the_process_by_sigkill() {
        // SAFETY: the child calls only `getpid`, `kill`, and `_exit`, all
        // async-signal-safe, and never returns into the harness.
        let pid = unsafe { libc::fork() };

        assert!(pid >= 0, "fork failed");

        if pid == 0 {
            hard_exit(&Reactor::new());
        }

        let mut status = 0;

        // SAFETY: `pid` is this thread's own child, reaped once.
        assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::os::windows::io::{FromRawHandle, IntoRawHandle, OwnedHandle};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::extension::floor::test_globals;

    /// Spawns `cmd /c <script>` and records it with its process handle. The
    /// returned stdin keeps a `pause` waiting until it is dropped.
    fn owned(script: &str) -> (i64, Option<std::process::ChildStdin>) {
        let mut child = Command::new("cmd")
            .args(["/c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn");
        let stdin = child.stdin.take();
        let pid = child.id();

        // SAFETY: `into_raw_handle` hands over the child's open process handle,
        // which nothing else owns afterwards.
        record(pid, unsafe {
            OwnedHandle::from_raw_handle(child.into_raw_handle())
        });

        (i64::from(pid), stdin)
    }

    fn is_reaped(pid: i64) -> bool {
        table().records.get(&(pid as u32)) == Some(&Record::Reaped)
            && !table().processes.contains_key(&(pid as u32))
    }

    #[test]
    fn a_killed_child_is_reaped_with_the_terminated_status() {
        let _globals = test_globals();
        let (pid, _stdin) = owned("pause");

        assert_eq!(kill(pid), Ok(Kill::Sent));
        assert_eq!(reap(pid), Ok(Exit::Exited(1)));
        assert!(is_reaped(pid));
    }

    #[test]
    fn a_child_that_exits_is_reaped_with_its_code() {
        let _globals = test_globals();
        let (pid, _stdin) = owned("exit 7");

        assert_eq!(reap(pid), Ok(Exit::Exited(7)));
    }

    /// Its exit code is also the one a killed child reports.
    #[test]
    fn a_child_that_exits_before_its_deadline_has_not_timed_out() {
        let _globals = test_globals();
        let (pid, _) = owned("exit 1");
        let key = pid as u32;
        let bound = Instant::now() + Duration::from_secs(10);
        while !has_ended(&table(), key) && Instant::now() < bound {
            std::thread::sleep(Duration::from_millis(5));
        }

        track(key, Some(Instant::now()), None).expect("ended child");
        while table().tasks[&key].deadline.is_some() && Instant::now() < bound {
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(table().tasks[&key].deadline, None);
        assert_eq!(reap(pid), Ok(Exit::Exited(1)));
    }

    #[test]
    fn a_child_that_ended_is_not_active_before_it_is_reaped() {
        let _globals = test_globals();
        let (running, _stdin) = owned("pause");
        let (ended, _) = owned("exit 0");
        let before = active();

        track(running as u32, None, None).expect("running child");
        track(ended as u32, None, None).expect("ended child");
        let deadline = Instant::now() + Duration::from_secs(10);
        while active() > before + 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(active(), before + 1);
        assert_eq!(reap(ended), Ok(Exit::Exited(0)));
        assert_eq!(kill(running), Ok(Kill::Sent));
        assert_eq!(reap(running), Ok(Exit::Exited(1)));
        assert_eq!(active(), before);
    }

    #[test]
    fn a_kill_after_the_reap_sends_nothing() {
        let _globals = test_globals();
        let (pid, _stdin) = owned("pause");

        assert_eq!(kill(pid), Ok(Kill::Sent));
        assert_eq!(reap(pid), Ok(Exit::Exited(1)));
        assert_eq!(kill(pid), Ok(Kill::AlreadyReaped));
        assert_eq!(reap(pid), Ok(Exit::Unobserved));
    }

    /// A kill of a child that already exited reports it sent: the child is ended.
    #[test]
    fn a_kill_of_an_exited_child_is_sent() {
        let _globals = test_globals();
        let (pid, _stdin) = owned("exit 3");

        let process = Arc::clone(&table().processes[&(pid as u32)]);

        // SAFETY: `process` is an open process handle for the wait.
        let waited = unsafe {
            windows_sys::Win32::System::Threading::WaitForSingleObject(
                process.as_raw_handle(),
                10_000,
            )
        };

        assert_eq!(waited, windows_sys::Win32::Foundation::WAIT_OBJECT_0);
        assert_eq!(kill(pid), Ok(Kill::Sent));
        assert_eq!(reap(pid), Ok(Exit::Exited(3)));
    }

    #[test]
    fn pids_the_table_does_not_hold_are_refused() {
        let _globals = test_globals();

        for pid in [0, -1, i64::MAX, i64::from(std::process::id())] {
            assert_eq!(kill(pid), Err(UNKNOWN_PROCESS.to_string()));
            assert_eq!(reap(pid), Err(UNKNOWN_PROCESS.to_string()));
        }
    }

    /// A blocking reap of a live child returns once another thread kills it.
    #[test]
    fn a_reap_waits_without_holding_the_table() {
        let _globals = test_globals();
        let (pid, _stdin) = owned("pause");
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            kill(pid)
        });

        assert_eq!(reap(pid), Ok(Exit::Exited(1)));
        assert_eq!(killer.join().expect("killer"), Ok(Kill::Sent));
    }
}
