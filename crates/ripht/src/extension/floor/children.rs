//! The children this process spawned through `ripht_process_run`, and the three
//! natives that end them: `ripht_process_kill`, `ripht_process_reap`, and
//! `ripht_process_hard_exit`.
//!
//! ```text
//! spawn_child  -> record(pid)          Live
//! kill(pid)    -> SIGKILL exactly pid  Live only; Reaped sends nothing
//! reap(pid)    -> waitid WNOWAIT pid   unlocked: wait until it is a zombie
//!              -> waitpid WNOHANG pid  locked: reap and mark Reaped together
//! ```
//!
//! Kill and reap act only on a pid this table holds, and only on that pid: never
//! a process group, never `waitpid(-1)`, so a child some other part of the host
//! spawned is never signaled or reaped here. A pid is signaled only while it is
//! `Live`, under the table lock, and the reap that frees it marks it `Reaped`
//! under that same lock. A zombie keeps its pid, so no kill can reach a process
//! that reused the pid of a child reaped here. The table remembers the last
//! [`REAPED_HISTORY`] reaped pids so a late kill or a second reap of one is a
//! no-op; an older one is refused [`UNKNOWN_PROCESS`] and is equally not
//! signaled.

#[cfg(unix)]
use std::collections::{BTreeMap, VecDeque};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The refusal for a pid this process did not spawn, or reaped too long ago to
/// remember.
#[cfg(unix)]
pub(crate) const UNKNOWN_PROCESS: &str = "unknown_process";

/// How many reaped pids the table remembers.
#[cfg(unix)]
const REAPED_HISTORY: usize = 1024;

/// The exit status a hard exit leaves where it cannot leave a signal: 128 plus
/// `SIGKILL`'s number, the status a shell reports for a SIGKILLed process.
const HARD_EXIT_STATUS: u8 = 137;

/// One spawned child.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum Record {
    /// Spawned and not yet reaped. The Windows spawn adds the process `HANDLE`
    /// here, so its kill and reap go by handle rather than by pid.
    Live,
    /// Reaped; its pid may already belong to another process.
    Reaped,
}

#[cfg(unix)]
struct Table {
    records: BTreeMap<u32, Record>,
    reaped: VecDeque<u32>,
}

#[cfg(unix)]
impl Table {
    const fn new() -> Self {
        Self {
            records: BTreeMap::new(),
            reaped: VecDeque::new(),
        }
    }

    fn mark_reaped(&mut self, pid: u32) {
        self.records.insert(pid, Record::Reaped);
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

#[cfg(unix)]
static TABLE: Mutex<Table> = Mutex::new(Table::new());

#[cfg(unix)]
fn table() -> MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a kill did.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kill {
    /// `SIGKILL` went to the pid.
    Sent,
    /// The pid was already reaped here; nothing was sent.
    AlreadyReaped,
}

/// What a reap observed.
#[cfg_attr(
    windows,
    expect(dead_code, reason = "the Windows spawn's reap constructs it")
)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    /// The child called `exit` with this status.
    Exited(i32),
    /// The child was ended by this signal.
    Signaled(i32),
    /// The child was reaped before this call, here or by a reaper outside this
    /// table, so its status is gone.
    Unobserved,
}

/// Records a child [`super::fork::spawn_child`] just spawned. A pid reaped
/// earlier and now reused by this spawn becomes `Live` again.
#[cfg(unix)]
pub(crate) fn record(pid: u32) {
    table().records.insert(pid, Record::Live);
}

/// Sends `SIGKILL` to `pid` when it is a live child of this table.
///
/// # Errors
///
/// [`UNKNOWN_PROCESS`] for a pid the table does not hold, or `kill: <os error>`.
#[cfg(unix)]
pub(crate) fn kill(pid: i64) -> Result<Kill, String> {
    let table = table();

    match u32::try_from(pid)
        .ok()
        .and_then(|pid| table.records.get(&pid))
    {
        None => Err(UNKNOWN_PROCESS.to_string()),
        Some(Record::Reaped) => Ok(Kill::AlreadyReaped),
        Some(Record::Live) => {
            let raw = pid_t(pid)?;

            // SAFETY: `kill` takes plain integers. `raw` is positive, so it names
            // exactly one process and never a group. The table lock is held and the
            // record is `Live`, so the pid has not been reaped here and cannot have
            // been reused.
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

    table.mark_reaped(key);

    Ok(exit)
}

/// Blocks until the child `pid` has ended, leaving it waitable.
#[cfg(unix)]
fn wait_until_waitable(pid: libc::pid_t) -> io::Result<()> {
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
                libc::WEXITED | libc::WNOWAIT,
            )
        };

        if waited == 0 {
            return Ok(());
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

/// Ends this process at once, without engine teardown, destructors, or exit
/// handlers: `SIGKILL` to itself, as a parent's kill would.
#[cfg(unix)]
pub(crate) fn hard_exit() -> ! {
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
#[cfg(windows)]
pub(crate) fn hard_exit() -> ! {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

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

        record(pid);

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

        record(pid);

        assert_eq!(reap(i64::from(pid)), Ok(Exit::Exited(7)));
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
    /// sends nothing: the record answers before any syscall.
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

        record(pid);
        wait_until_waitable(pid as libc::pid_t).expect("child ends");
        assert_eq!(try_reap(pid), pid as libc::pid_t);

        assert_eq!(reap(i64::from(pid)), Ok(Exit::Unobserved));
        assert_eq!(kill(i64::from(pid)), Ok(Kill::AlreadyReaped));
    }

    /// The history is bounded: the oldest reaped pids are forgotten, and a pid
    /// reused by a newer spawn stays live.
    #[test]
    fn the_reaped_history_is_bounded() {
        let mut table = Table::new();
        let last = u32::try_from(REAPED_HISTORY).expect("small") + 1;

        table.records.insert(1, Record::Live);
        table.mark_reaped(1);
        table.records.insert(1, Record::Live);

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
            hard_exit();
        }

        let mut status = 0;

        // SAFETY: `pid` is this thread's own child, reaped once.
        assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
    }
}
