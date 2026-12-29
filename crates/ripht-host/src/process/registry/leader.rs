//! The launched child that leads an owned process group, and the only code that
//! signals or reaps one.
//!
//! A child keeps its PID, which is also its group's number, until its parent
//! reaps it. [`Leader::retire`] reaps, and only after every member of the group
//! has ended; from then on nothing is signaled.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
#[cfg(target_os = "macos")]
use std::num::NonZeroU32;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use crate::process::inheritance::{ChildDescriptors, restore_open_file_limit};
use crate::process::{
    ProcessIdentity, ProcessIdentityError, ProcessRegistryError, ProcessSignal,
    ProcessSignalOutcome,
};

/// How long `exit` waits for launches that other threads have started.
const EXIT_LIMIT: Duration = Duration::from_secs(1);

/// The groups `exit` kills; mirrors the process's one table of children. `exit`
/// ends every thread without running a destructor, so a [`Leader`] alone cannot.
static GROUPS: AtomicPtr<OwnedGroups> = AtomicPtr::new(std::ptr::null_mut());

/// The groups one process launched. A forked copy inherits its parent's, perhaps
/// locked or with a launch half done, and opens its own when it launches.
struct OwnedGroups {
    process: u32,
    groups: Mutex<Groups>,
}

#[derive(Default)]
struct Groups {
    leaders: HashSet<ProcessIdentity>,
    /// Launches whose child is not in `leaders` yet.
    launching: usize,
    exiting: bool,
}

impl OwnedGroups {
    /// This process's groups, or `None` when it has launched nothing.
    fn current() -> Option<&'static Self> {
        // SAFETY: the pointer is null or one that `open` published, and
        // nothing frees those.
        let owned = unsafe { GROUPS.load(Ordering::Acquire).as_ref() }?;

        (owned.process == std::process::id()).then_some(owned)
    }

    fn open() -> &'static Self {
        let inherited = GROUPS.load(Ordering::Acquire);

        if let Some(owned) = Self::current() {
            return owned;
        }

        // SAFETY: the handler is a function of this program and never unwinds.
        unsafe { libc::atexit(kill_groups_at_exit) };

        let opened = Self {
            process: std::process::id(),
            groups: Mutex::default(),
        };

        // The first lock of a mutex allocates on macOS, which the exit handler
        // must not do.
        drop(opened.lock());

        let opened = Box::into_raw(Box::new(opened));
        let owned =
            match GROUPS.compare_exchange(inherited, opened, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => opened,
                // Another thread of this process opened them first.
                Err(first) => first,
            };

        // SAFETY: as in `current`, and never null.
        unsafe { &*owned }
    }

    fn lock(&self) -> MutexGuard<'_, Groups> {
        self.groups
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

/// A launch that `exit` waits for, until its child is in `leaders`.
struct Launch {
    owned: &'static OwnedGroups,
}

impl Launch {
    fn begin() -> io::Result<Self> {
        let owned = OwnedGroups::open();
        let mut groups = owned.lock();

        if groups.exiting {
            return Err(io::Error::other("the program is exiting"));
        }

        groups.launching += 1;

        Ok(Self { owned })
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        self.owned.lock().launching -= 1;
    }
}

pub(super) struct Leader {
    program: OsString,
    child: Child,
    identity: ProcessIdentity,
    state: State,
}

enum State {
    /// The unreaped leader reserves the group's number.
    Unreaped,
    /// Every member has ended, and only the exit status is left to collect.
    GroupEnded,
    Reaped(ExitStatus),
}

#[derive(Clone, Copy)]
pub(super) enum Recipient {
    Leader,
    Group,
}

impl Leader {
    /// Starts `command` as the leader of a session and process group of its own.
    pub(super) fn spawn(mut command: Command) -> io::Result<Self> {
        let launch = Launch::begin()?;
        let program = command.get_program().to_owned();

        prepare_child(&mut command);

        #[cfg(target_os = "linux")]
        let mut child = spawn_from_lasting_thread(command)?;
        #[cfg(not(target_os = "linux"))]
        let mut child = command.spawn()?;
        let identity = match unreaped_identity(child.id()) {
            Ok(identity) => identity,
            Err(error) => {
                if pid_has_exited(child.id()).is_ok() {
                    // SAFETY: the unreaped child reserves its group's number.
                    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };

                    child.wait()?;
                }

                return Err(io::Error::other(error));
            }
        };

        launch.owned.lock().leaders.insert(identity);

        Ok(Self {
            program,
            child,
            identity,
            state: State::Unreaped,
        })
    }

    /// The program as its [`Command`] named it.
    pub(super) fn program(&self) -> OsString {
        self.program.clone()
    }

    pub(super) fn cleanup_error(&self, source: io::Error) -> ProcessRegistryError {
        ProcessRegistryError::Cleanup {
            program: self.program(),
            pid: self.id(),
            source,
        }
    }

    pub(super) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn identity(&self) -> ProcessIdentity {
        self.identity
    }

    pub(super) fn take_output(&mut self) -> io::Result<(ChildStdout, ChildStderr)> {
        self.child
            .stdout
            .take()
            .zip(self.child.stderr.take())
            .ok_or_else(|| io::Error::other("the child's output was not a pipe"))
    }

    pub(super) fn exit_status(&self) -> Option<ExitStatus> {
        match self.state {
            State::Reaped(status) => Some(status),
            State::Unreaped | State::GroupEnded => None,
        }
    }

    /// Leaves the child unreaped. Fails with `ECHILD` once other code has reaped
    /// it, also when its PID names a newer child.
    pub(super) fn has_exited(&self) -> io::Result<bool> {
        let exited = pid_has_exited(self.id())?;
        let is_newer = unreaped_identity(self.id()).is_ok_and(|current| current != self.identity);

        if is_newer {
            return Err(io::Error::from_raw_os_error(libc::ECHILD));
        }

        Ok(exited)
    }

    pub(super) fn signal(
        &self,
        recipient: Recipient,
        signal: ProcessSignal,
    ) -> io::Result<ProcessSignalOutcome> {
        if !matches!(self.state, State::Unreaped) {
            return Ok(ProcessSignalOutcome::Gone);
        }

        let exited = match self.has_exited() {
            Ok(exited) => exited,
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                return Ok(ProcessSignalOutcome::Gone);
            }
            Err(error) => return Err(error),
        };
        let pid = self.id() as libc::pid_t;
        let target = match recipient {
            Recipient::Leader if exited => return Ok(ProcessSignalOutcome::Gone),
            Recipient::Leader => pid,
            Recipient::Group => -pid,
        };

        // SAFETY: the unreaped child reserves `pid` as a PID and as a group
        // number, and reaping it needs `&mut self`.
        if unsafe { libc::kill(target, signal.native()) } == 0 {
            return Ok(ProcessSignalOutcome::Signaled);
        }

        let error = io::Error::last_os_error();

        match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(ProcessSignalOutcome::Gone),
            // macOS refuses to signal a group whose members have all exited or
            // are exiting, and lists neither as a process.
            Some(libc::EPERM) if exited || ProcessIdentity::read(self.id()) == Ok(None) => {
                Ok(ProcessSignalOutcome::Gone)
            }
            _ => Err(error),
        }
    }

    /// Kills the group, waits until `confirm` finds every member ended, then
    /// reaps the leader. A failed attempt leaves the leader unreaped.
    pub(super) fn retire(
        &mut self,
        deadline: Instant,
        confirm: impl FnOnce(u32, Instant) -> io::Result<()>,
    ) -> io::Result<ExitStatus> {
        if matches!(self.state, State::Unreaped) {
            self.has_exited()?;

            if let Err(error) = confirm(self.id(), deadline) {
                let _ = self.signal(Recipient::Group, ProcessSignal::Kill);

                return Err(error);
            }

            self.forget();

            self.state = State::GroupEnded;
        }

        self.reap(deadline)
    }

    /// Takes the group out of what `exit` kills.
    fn forget(&self) {
        if let Some(owned) = OwnedGroups::current() {
            owned.lock().leaders.remove(&self.identity);
        }
    }

    /// Collects the exit status of a leader that has ended. macOS can report
    /// the exit a moment before the status can be collected.
    fn reap(&mut self, deadline: Instant) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.state = State::Reaped(status);

                return Ok(status);
            }

            let remaining = deadline.saturating_duration_since(Instant::now());

            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "owned child did not become collectible before the cleanup deadline",
                ));
            }

            thread::sleep(remaining.min(Duration::from_millis(1)));
        }
    }
}

impl Drop for Leader {
    /// Also forgets a child that other code reaped.
    fn drop(&mut self) {
        self.forget();
    }
}

fn prepare_child(command: &mut Command) {
    #[cfg(target_os = "linux")]
    let host = std::process::id();
    let mut descriptors = ChildDescriptors::prepare();

    // SAFETY: this runs after fork and before exec, and makes only
    // async-signal-safe libc calls that do not allocate.
    unsafe {
        command.pre_exec(move || {
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(io::Error::last_os_error());
                }
                // The host ended before the call above took effect.
                if libc::getppid().unsigned_abs() != host {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
            }
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&raw mut empty);
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const empty, std::ptr::null_mut());
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGPIPE] {
                libc::signal(signal, libc::SIG_DFL);
            }
            descriptors.close_on_exec_above(libc::STDERR_FILENO);
            restore_open_file_limit();
            Ok(())
        });
    }
}

/// Forks from a thread that lasts as long as the child, because Linux sends the
/// parent-death signal when the thread that forked ends. The main thread lasts
/// as long as the program; any other caller gets a thread for its child.
#[cfg(target_os = "linux")]
fn spawn_from_lasting_thread(mut command: Command) -> io::Result<Child> {
    // SAFETY: both calls only read the caller's identity.
    if unsafe { libc::gettid() == libc::getpid() } {
        return command.spawn();
    }

    let (started, child) = std::sync::mpsc::channel();

    thread::Builder::new()
        .name("owned-launch".to_owned())
        .spawn(move || {
            let launched = command.spawn();
            let pid = launched.as_ref().ok().map(Child::id);
            let _ = started.send(launched);

            if let Some(pid) = pid {
                wait_for_exit(pid);
            }
        })?;

    child
        .recv()
        .map_err(|_| io::Error::other("the launch thread ended"))?
}

/// Waits until the child `pid` has exited, and leaves it unreaped.
#[cfg(target_os = "linux")]
fn wait_for_exit(pid: u32) {
    let mut information = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();

    loop {
        // SAFETY: `information` is writable, and `WNOWAIT` leaves the child to
        // be reaped by its owner.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                information.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };

        if result == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// Fails with `ECHILD` when `pid` is no child of this process: other code reaped
/// it, or this is a forked copy of its parent.
pub(in crate::process) fn pid_has_exited(pid: u32) -> io::Result<bool> {
    let mut information = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: `information` is writable, and `WNOWAIT` leaves the child to be
    // reaped later.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            information.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: the storage started zeroed, which is a valid `siginfo_t`.
    let information = unsafe { information.assume_init() };
    // SAFETY: `waitid` fills in the PID or, for a child that still runs, leaves
    // it zero.
    let reported = unsafe { information.si_pid() } != 0;

    // macOS also reports a child that is only stopped.
    Ok(reported && information.si_code != libc::CLD_STOPPED)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn unreaped_identity(pid: u32) -> Result<ProcessIdentity, ProcessIdentityError> {
    ProcessIdentity::read(pid)?.ok_or(ProcessIdentityError::IdentityUnavailable(pid))
}

/// Reads `pid` as [`ProcessIdentity::read`] does, with the start time in
/// microseconds, and also answers for a child that has exited and is not reaped.
#[cfg(target_os = "macos")]
pub(super) fn unreaped_identity(pid: u32) -> Result<ProcessIdentity, ProcessIdentityError> {
    /// The `arg` of `PROC_PIDTBSDINFO` that also finds exited processes.
    const INCLUDE_EXITED: u64 = 1;

    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let mut information = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    // SAFETY: `information` is writable for `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            INCLUDE_EXITED,
            information.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return Err(ProcessIdentityError::Inspect(
            io::Error::last_os_error().to_string(),
        ));
    }

    // SAFETY: the call filled the whole structure.
    let information = unsafe { information.assume_init() };
    let start_token = information
        .pbi_start_tvsec
        .saturating_mul(1_000_000)
        .saturating_add(information.pbi_start_tvusec);

    Ok(ProcessIdentity {
        parent: NonZeroU32::new(information.pbi_ppid),
        ..ProcessIdentity::from_start_token(pid, start_token)?
    })
}

/// `exit` may run in a signal handler that interrupted any code, so nothing
/// here allocates or waits for a lock without a limit.
extern "C" fn kill_groups_at_exit() {
    let Some(owned) = OwnedGroups::current() else {
        return;
    };
    let deadline = Instant::now() + EXIT_LIMIT;

    loop {
        let groups = match owned.groups.try_lock() {
            Ok(groups) => Some(groups),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };

        if let Some(mut groups) = groups {
            groups.exiting = true;

            for leader in &groups.leaders {
                let leader = leader.pid().get();

                if pid_has_exited(leader).is_ok() {
                    // SAFETY: an unreaped child of this program has this PID,
                    // and `Leader::retire` takes a child out of `leaders`
                    // before it reaps it.
                    unsafe { libc::kill(-(leader as libc::pid_t), libc::SIGKILL) };
                }
            }

            if groups.launching == 0 {
                return;
            }
        }

        if Instant::now() >= deadline {
            return;
        }

        thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests;
