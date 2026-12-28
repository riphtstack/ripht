//! The launched child that leads an owned process group, and the only code that
//! signals or reaps one.
//!
//! A child keeps its PID, which is also its group's number, until its parent
//! reaps it. [`Leader::retire`] reaps, and only after every member of the group
//! has ended; from then on nothing is signaled.

use std::collections::BTreeSet;
use std::io;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus};
use std::sync::{Mutex, MutexGuard, Once, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use crate::process::{ProcessSignal, ProcessSignalOutcome};

/// How long `exit` waits for launches that other threads have started.
const EXIT_LIMIT: Duration = Duration::from_secs(1);

/// The groups `exit` kills. `exit` ends every thread without running a
/// destructor, so a [`Leader`] alone can't.
static GROUPS: Mutex<Groups> = Mutex::new(Groups {
    leaders: BTreeSet::new(),
    launching: 0,
    exiting: false,
});

struct Groups {
    leaders: BTreeSet<u32>,
    /// Launches whose child isn't in `leaders` yet.
    launching: usize,
    exiting: bool,
}

pub(super) struct Leader {
    child: Child,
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
    /// Starts `command`, which must make its child lead a process group.
    pub(super) fn spawn(command: &mut Command) -> io::Result<Self> {
        static EXIT_HANDLER: Once = Once::new();

        EXIT_HANDLER.call_once(|| {
            // SAFETY: the handler is a function of this program, never unwinds
            // and takes no lock without a limit.
            unsafe { libc::atexit(kill_groups_at_exit) };
        });

        {
            let mut groups = groups();

            if groups.exiting {
                return Err(io::Error::other("the program is exiting"));
            }

            groups.launching += 1;
        }

        let child = command.spawn();
        let mut groups = groups();

        groups.launching -= 1;

        let child = child?;

        groups.leaders.insert(child.id());

        Ok(Self::new(child))
    }

    /// Takes a child that leads a process group of its own.
    pub(super) fn new(child: Child) -> Self {
        Self {
            child,
            state: State::Unreaped,
        }
    }

    pub(super) fn id(&self) -> u32 {
        self.child.id()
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

    pub(super) fn has_exited(&self) -> io::Result<bool> {
        has_exited(self.id())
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
            // macOS refuses to signal a group that has only exited members.
            Some(libc::EPERM) if exited => Ok(ProcessSignalOutcome::Gone),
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

            groups().leaders.remove(&self.id());

            self.state = State::GroupEnded;
        }

        self.reap(deadline)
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
    /// Forgets a child that other code reaped before [`Leader::retire`] could.
    fn drop(&mut self) {
        groups().leaders.remove(&self.id());
    }
}

/// Whether the child `pid` has exited, leaving it unreaped.
///
/// Fails with `ECHILD` when `pid` is no longer this process's child: other
/// code reaped it, or this is a forked copy of its parent.
fn has_exited(pid: u32) -> io::Result<bool> {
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

    // SAFETY: the storage started zeroed, and a zero PID is what `WNOHANG`
    // reports for a child that is still running.
    Ok(unsafe { information.assume_init().si_pid() } != 0)
}

fn groups() -> MutexGuard<'static, Groups> {
    GROUPS.lock().unwrap_or_else(|error| error.into_inner())
}

extern "C" fn kill_groups_at_exit() {
    let deadline = Instant::now() + EXIT_LIMIT;

    loop {
        let groups = match GROUPS.try_lock() {
            Ok(groups) => Some(groups),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };

        if let Some(mut groups) = groups {
            groups.exiting = true;

            for leader in &groups.leaders {
                if has_exited(*leader).is_ok() {
                    // SAFETY: the child is unreaped, and `Leader::retire` takes
                    // it out of `leaders` before it reaps it.
                    unsafe { libc::kill(-(*leader as libc::pid_t), libc::SIGKILL) };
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
