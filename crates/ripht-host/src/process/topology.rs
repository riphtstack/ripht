//! Reuse-safe process-tree snapshots and portable signaling.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;

use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

use super::{
    Parents, ProcessIdentity, ProcessIdentityError, ProcessSample, ProcessSampler, descendants,
    parents,
};

/// Portable signal that can be delivered to an exact [`ProcessIdentity`].
///
/// On Unix, these map to `SIGTERM`, `SIGURG`, and `SIGKILL`. On Windows, only
/// [`ProcessSignal::Kill`] (`TerminateProcess`) is supported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessSignal {
    /// Request a clean, graceful shutdown (`SIGTERM` on Unix).
    Terminate,
    /// Signal a service root to start draining (`SIGURG` on Unix).
    Urgent,
    /// Terminate the process immediately (`SIGKILL` on Unix,
    /// `TerminateProcess` on Windows).
    Kill,
}

#[cfg(unix)]
impl ProcessSignal {
    pub(super) fn native(self) -> libc::c_int {
        match self {
            Self::Terminate => libc::SIGTERM,
            Self::Urgent => libc::SIGURG,
            Self::Kill => libc::SIGKILL,
        }
    }
}

/// Error returned when delivering a [`ProcessSignal`] to a specific
/// [`ProcessIdentity`] failed: the operating system refused the signal, or the
/// identity could not be checked.
#[derive(Debug)]
pub struct ProcessSignalError {
    identity: ProcessIdentity,
    signal: ProcessSignal,
    source: io::Error,
}

impl ProcessSignalError {
    /// Returns the exact process identity that could not be signaled.
    pub fn identity(&self) -> ProcessIdentity {
        self.identity
    }

    /// Returns the signal that was attempted.
    pub fn signal(&self) -> ProcessSignal {
        self.signal
    }
}

impl fmt::Display for ProcessSignalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "could not send {:?} to process {}: {}",
            self.signal, self.identity, self.source
        )
    }
}

impl std::error::Error for ProcessSignalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.source()
    }
}

/// Error returned when capturing or refreshing a [`ProcessTopology`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ProcessTopologyError {
    /// The requested root PID was not running when the snapshot was taken.
    RootMissing(u32),
    /// One of the PIDs passed in `advertised` names a process outside the tree
    /// of `root_pid`.
    NotDescendant {
        /// Root PID whose tree was being captured.
        root_pid: u32,
        /// PID that did not descend from `root_pid`.
        pid: u32,
    },
    /// No process has this PID, which was passed in `advertised`.
    MemberMissing(u32),
    /// Reading or revalidating a process identity failed.
    Identity(ProcessIdentityError),
}

impl fmt::Display for ProcessTopologyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootMissing(pid) => write!(formatter, "root process {pid} is no longer running"),
            Self::NotDescendant { root_pid, pid } => {
                write!(
                    formatter,
                    "process {pid} is not owned by root process {root_pid}"
                )
            }
            Self::MemberMissing(pid) => {
                write!(formatter, "advertised process {pid} is not running")
            }
            Self::Identity(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ProcessTopologyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Identity(error) => error.source(),
            _ => None,
        }
    }
}

impl From<ProcessIdentityError> for ProcessTopologyError {
    fn from(error: ProcessIdentityError) -> Self {
        Self::Identity(error)
    }
}

/// Snapshot of a root process and the exact [`ProcessIdentity`] of every
/// descendant captured beneath it.
///
/// Use `ProcessTopology` when you need to remember a worker tree and later
/// check which members are still alive, sample resource usage, or signal every
/// surviving member during teardown. Every lookup and signal checks each
/// member's start token first, so a PID that names another process by then is
/// left alone. Linux and Windows hold on to the checked process while they
/// signal it. macOS cannot: a PID recycled between the check and the signal
/// would still be signaled.
///
/// A process that cannot be read is not in the tree, and neither is what it
/// started: Windows protects some, and macOS lets only root read a setuid
/// program.
///
/// While the tree is read on Linux or macOS, a new process can get the PID of a
/// member that just ended. It is left out, unless the parent of that member
/// ended in the same moment. A program it started in that moment is not left
/// out.
///
/// Windows gives the PID of an ended process to a new one, while the children
/// of the ended process still name that PID as their parent's. A process that
/// started before its parent is therefore not in the tree. Start times follow
/// the system clock, so after the clock was set back the tree can hold a
/// stranger or miss a child. To end a tree you started on Windows, start it in a
/// job object.
#[derive(Clone, Debug)]
pub struct ProcessTopology {
    root: ProcessIdentity,
    processes: BTreeMap<u32, ProcessIdentity>,
}

impl ProcessTopology {
    /// Captures `root_pid` and its live descendants while verifying that every
    /// PID listed in `advertised` actually descends from `root_pid`.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessTopologyError`] if `root_pid` is missing, any
    /// `advertised` PID is outside the root's tree or names no process, or the
    /// root cannot be read.
    pub fn capture(
        root_pid: u32,
        advertised: &BTreeSet<u32>,
    ) -> Result<Self, ProcessTopologyError> {
        let root =
            ProcessIdentity::read(root_pid)?.ok_or(ProcessTopologyError::RootMissing(root_pid))?;

        Self::capture_tree(root, advertised)
    }

    /// A tree that holds only `root` until [`Self::refresh_descendants`] adds
    /// its descendants.
    pub(crate) fn rooted_at(root: ProcessIdentity) -> Self {
        Self {
            root,
            processes: BTreeMap::from([(root.pid().get(), root)]),
        }
    }

    fn capture_tree(
        root: ProcessIdentity,
        advertised: &BTreeSet<u32>,
    ) -> Result<Self, ProcessTopologyError> {
        let root_pid = root.pid().get();
        let parents = process_census();
        // The census names the root by PID alone.
        if !root.is_current()? {
            return Err(ProcessTopologyError::RootMissing(root_pid));
        }

        let mut topology = Self::rooted_at(root);
        topology.processes.extend(descendants(&parents, root));

        let outside = advertised
            .iter()
            .find(|pid| !topology.contains_captured(**pid));
        let Some(&pid) = outside else {
            return Ok(topology);
        };

        // Windows still finds the identity of an ended process while a handle to
        // it is open, but lists only running ones.
        Err(if process_census().contains_key(&pid) {
            ProcessTopologyError::NotDescendant { root_pid, pid }
        } else {
            ProcessTopologyError::MemberMissing(pid)
        })
    }

    /// Returns the exact [`ProcessIdentity`] of the tree's root process.
    pub fn root(&self) -> ProcessIdentity {
        self.root
    }

    /// Returns `true` if `pid` was recorded in this snapshot (without
    /// re-checking whether it is still running).
    pub fn contains_captured(&self, pid: u32) -> bool {
        self.processes.contains_key(&pid)
    }

    /// Returns `true` if `pid` is in this snapshot and the OS still has that
    /// exact process instance running.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessTopologyError::Identity`] if the OS cannot be queried.
    pub fn contains(&self, pid: u32) -> Result<bool, ProcessTopologyError> {
        let Some(identity) = self.processes.get(&pid) else {
            return Ok(false);
        };

        identity.is_current().map_err(Into::into)
    }

    /// Scans the OS process table and adds any new descendants that spawned
    /// under [`Self::root`] since the previous capture.
    ///
    /// Adds nothing once the root has exited: its PID may name another process,
    /// whose children do not belong to this tree.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessTopologyError::Identity`] if the root's identity cannot
    /// be read.
    pub fn refresh_descendants(&mut self) -> Result<(), ProcessTopologyError> {
        let parents = process_census();
        // Checked after the census, so the PID was the root's while it ran.
        if self.root.is_current()? {
            self.processes.extend(descendants(&parents, self.root));
        }

        Ok(())
    }

    /// Returns all captured members that are still alive with their original
    /// start token.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessTopologyError::Identity`] if revalidating a member
    /// fails.
    pub fn matching(&self) -> Result<Vec<ProcessIdentity>, ProcessTopologyError> {
        self.processes
            .values()
            .copied()
            .filter_map(|identity| match identity.is_current() {
                Ok(true) => Some(Ok(identity)),
                Ok(false) => None,
                Err(error) => Some(Err(ProcessTopologyError::Identity(error))),
            })
            .collect()
    }

    /// Samples CPU, memory, and process count for the root tree using
    /// `sampler`.
    ///
    /// Returns `Ok(None)` if the root process has exited or its PID was reused.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessTopologyError::Identity`] if the root cannot be
    /// revalidated.
    pub fn sample(
        &self,
        sampler: &mut ProcessSampler,
    ) -> Result<Option<ProcessSample>, ProcessTopologyError> {
        sampler.sample_tree(self.root).map_err(Into::into)
    }

    /// Sends `signal` to every captured member that is still running with its
    /// original start token.
    ///
    /// Attempts every member independently and returns the ones it could not
    /// signal, so one failure never aborts teardown of the rest of the tree. A
    /// member whose identity cannot be checked is not signaled and is among
    /// them: macOS lets only root read a setuid program.
    #[must_use]
    pub fn signal_all(&self, signal: ProcessSignal) -> Vec<ProcessSignalError> {
        self.processes
            .values()
            .filter_map(|identity| signal_exact(*identity, signal).err())
            .collect()
    }
}

fn process_census() -> Parents {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );

    parents(&system)
}

/// Signals an exact process, which may be another program's child.
///
/// macOS has no handle that names a process: there its PID could be reused
/// between the identity check and `kill`, two system calls apart. A process
/// this program launched is signaled through the registry instead, where the
/// unreaped child keeps its PID.
#[cfg(unix)]
pub(super) fn signal_exact(
    identity: ProcessIdentity,
    signal: ProcessSignal,
) -> Result<(), ProcessSignalError> {
    let refused = |source| ProcessSignalError {
        identity,
        signal,
        source,
    };
    let pid = identity.pid().get() as libc::pid_t;

    #[cfg(target_os = "linux")]
    let process = match HeldProcess::open(pid) {
        Ok(process) => process,
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
        Err(error) => return Err(refused(error)),
    };

    if !identity
        .is_current()
        .map_err(|error| refused(io::Error::other(error)))?
    {
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    let sent = process.signal(signal);
    #[cfg(not(target_os = "linux"))]
    let sent = signal_pid(pid, signal);

    match sent {
        Err(error) if error.raw_os_error() != Some(libc::ESRCH) => Err(refused(error)),
        _ => Ok(()),
    }
}

/// The process a PID named when it was opened. The descriptor never names
/// another one, so a signal sent through it cannot reach a process that took the
/// PID.
#[cfg(target_os = "linux")]
struct HeldProcess {
    pid: libc::pid_t,
    /// `None` where the kernel (before 5.3) or a seccomp filter has no
    /// `pidfd_open`.
    descriptor: Option<std::os::fd::OwnedFd>,
}

#[cfg(target_os = "linux")]
impl HeldProcess {
    fn open(pid: libc::pid_t) -> io::Result<Self> {
        use rustix::io::Errno;
        use rustix::process::{Pid, PidfdFlags, pidfd_open};

        let process = Pid::from_raw(pid).ok_or(Errno::SRCH)?;
        let descriptor = match pidfd_open(process, PidfdFlags::empty()) {
            Ok(descriptor) => Some(descriptor),
            Err(Errno::NOSYS | Errno::PERM) => None,
            Err(error) => return Err(error.into()),
        };

        Ok(Self { pid, descriptor })
    }

    fn signal(&self, signal: ProcessSignal) -> io::Result<()> {
        use std::os::fd::AsRawFd;

        let Some(descriptor) = &self.descriptor else {
            return signal_pid(self.pid, signal);
        };

        // SAFETY: the descriptor is open, and a null `siginfo_t` asks for the
        // information `kill` sends.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                descriptor.as_raw_fd(),
                signal.native(),
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };

        if sent == -1 {
            return Err(io::Error::last_os_error());
        }

        Ok(())
    }
}

#[cfg(unix)]
fn signal_pid(pid: libc::pid_t, signal: ProcessSignal) -> io::Result<()> {
    // SAFETY: `kill` takes plain integers.
    if unsafe { libc::kill(pid, signal.native()) } == -1 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Ends an exact process with `TerminateProcess`, the only signal Windows can
/// deliver to another process.
///
/// The identity is checked through an open handle: Windows does not reuse a
/// PID while a handle to its process is open, so the instance checked is the
/// instance ended.
#[cfg(windows)]
pub(super) fn signal_exact(
    identity: ProcessIdentity,
    signal: ProcessSignal,
) -> Result<(), ProcessSignalError> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, FALSE};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        TerminateProcess,
    };

    let refused = |source| ProcessSignalError {
        identity,
        signal,
        source,
    };
    if signal != ProcessSignal::Kill {
        return Err(refused(io::Error::new(
            io::ErrorKind::Unsupported,
            "only kill is delivered to a Windows process",
        )));
    }
    // SAFETY: `OpenProcess` reads only its three arguments.
    let handle = unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            FALSE,
            identity.pid().get(),
        )
    };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        // No process has this PID.
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(());
        }
        return Err(refused(error));
    }
    // SAFETY: `OpenProcess` succeeded, so `handle` is open and owned here.
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    if !identity
        .is_current()
        .map_err(|error| refused(io::Error::other(error)))?
    {
        return Ok(());
    }
    if has_exited(&process) {
        return Ok(());
    }
    // SAFETY: `process` is open with `PROCESS_TERMINATE`.
    if unsafe { TerminateProcess(process.as_raw_handle(), 1) } == 0 {
        let error = io::Error::last_os_error();
        // The process exited between the check and the call.
        if !has_exited(&process) {
            return Err(refused(error));
        }
    }

    Ok(())
}

#[cfg(windows)]
fn has_exited(process: &std::os::windows::io::OwnedHandle) -> bool {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // SAFETY: `process` is an open process handle with `PROCESS_SYNCHRONIZE`.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_OBJECT_0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child that runs until it is killed.
    fn idle_child() -> std::process::Child {
        #[cfg(unix)]
        let mut command = std::process::Command::new("/bin/sleep");
        #[cfg(unix)]
        command.arg("30");

        // `pause` waits on its piped stdin.
        #[cfg(windows)]
        let mut command = std::process::Command::new("cmd");
        #[cfg(windows)]
        command
            .args(["/d", "/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null());

        command.spawn().expect("start an idle child")
    }

    #[test]
    fn a_refused_signal_prints_its_cause_once() {
        let error = ProcessSignalError {
            identity: ProcessIdentity::current().expect("this process"),
            signal: ProcessSignal::Kill,
            source: io::Error::other("not permitted"),
        };

        assert!(error.to_string().ends_with(": not permitted"), "{error}");
        assert!(std::error::Error::source(&error).is_none());
    }

    #[test]
    fn current_process_is_a_one_member_topology() {
        let topology = ProcessTopology::capture(std::process::id(), &BTreeSet::new())
            .expect("capture current topology");

        assert_eq!(topology.root().pid().get(), std::process::id());
        assert!(
            topology
                .matching()
                .expect("match topology")
                .contains(&topology.root())
        );
    }

    #[test]
    fn a_parent_cannot_be_advertised_as_its_childs_owned_process() {
        let current = ProcessIdentity::current().expect("current identity");
        let parent = current.parent().expect("test process parent").get();
        let advertised = BTreeSet::from([current.pid().get(), parent]);

        assert!(matches!(
            ProcessTopology::capture(current.pid().get(), &advertised),
            Err(ProcessTopologyError::NotDescendant { pid, .. }) if pid == parent
        ));
    }

    #[test]
    fn a_missing_root_is_rejected() {
        assert!(matches!(
            ProcessTopology::capture(u32::MAX, &BTreeSet::new()),
            Err(ProcessTopologyError::RootMissing(u32::MAX))
        ));
    }

    /// A retained member is evidence about one process instance, not a claim on
    /// its PID. Worker teardown signals members long after they were recorded,
    /// so a PID the operating system has since handed to something else must
    /// come back refused rather than killed.
    #[test]
    fn a_recycled_member_identifier_is_never_signaled() {
        let mut sentinel = idle_child();
        let live = ProcessIdentity::read(sentinel.id())
            .expect("read sentinel identity")
            .expect("live sentinel");
        let recycled =
            ProcessIdentity::from_start_token(live.pid().get(), live.start_token().wrapping_add(1))
                .expect("recycled sentinel identity");
        let topology = ProcessTopology {
            root: ProcessIdentity::current().expect("current identity"),
            processes: BTreeMap::from([(recycled.pid().get(), recycled)]),
        };

        let refused = topology.signal_all(ProcessSignal::Kill);

        assert!(refused.is_empty());
        assert!(live.is_current().expect("revalidate sentinel"));
        sentinel.kill().expect("stop sentinel");
        sentinel.wait().expect("reap sentinel");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_held_process_that_ended_is_not_confused_with_the_new_owner_of_its_pid() {
        let sleep = || {
            std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep")
        };
        let mut ended = sleep();
        let mut new_owner = sleep();
        let mut held = HeldProcess::open(ended.id() as libc::pid_t).expect("open the process");

        ended.kill().expect("end the process");
        ended.wait().expect("reap the process");
        held.pid = new_owner.id() as libc::pid_t;

        let signaled = held.signal(ProcessSignal::Kill);
        let still_runs = new_owner.try_wait().expect("check the new owner").is_none();

        new_owner.kill().expect("stop the new owner");
        new_owner.wait().expect("reap the new owner");

        assert_eq!(
            signaled.expect_err("the held process ended").raw_os_error(),
            Some(libc::ESRCH)
        );
        assert!(still_runs);
    }

    #[test]
    fn a_root_that_ends_during_the_capture_is_missing() {
        let current = ProcessIdentity::current().expect("current identity");
        let ended = ProcessIdentity::from_start_token(
            current.pid().get(),
            current.start_token().wrapping_add(1),
        )
        .expect("identity of an ended root");

        assert!(matches!(
            ProcessTopology::capture_tree(ended, &BTreeSet::new()),
            Err(ProcessTopologyError::RootMissing(pid)) if pid == ended.pid().get()
        ));
    }

    #[test]
    fn a_refresh_ignores_the_children_of_a_process_that_took_the_roots_pid() {
        let mut child = idle_child();
        let current = ProcessIdentity::current().expect("current identity");
        let ended = ProcessIdentity::from_start_token(
            current.pid().get(),
            current.start_token().wrapping_add(1),
        )
        .expect("identity of an ended root");
        let mut topology = ProcessTopology::rooted_at(ended);

        let refreshed = topology.refresh_descendants();

        child.kill().expect("stop child");
        child.wait().expect("reap child");
        refreshed.expect("refresh an ended root");

        assert!(!topology.contains_captured(child.id()));
    }

    #[test]
    fn a_running_child_belongs_to_the_tree() {
        let mut child = idle_child();

        let topology = ProcessTopology::capture(std::process::id(), &BTreeSet::from([child.id()]));
        let sample = ProcessIdentity::current()
            .and_then(|current| ProcessSampler::default().sample_tree(current));

        child.kill().expect("stop child");
        child.wait().expect("reap child");

        assert!(
            topology
                .expect("capture the tree")
                .contains_captured(child.id())
        );
        assert!(
            sample
                .expect("sample the tree")
                .expect("running tree")
                .process_count
                >= 2
        );
    }

    #[test]
    fn an_advertised_process_that_has_ended_is_missing() {
        let mut child = idle_child();
        child.kill().expect("stop child");
        child.wait().expect("reap child");

        assert!(matches!(
            ProcessTopology::capture(std::process::id(), &BTreeSet::from([child.id()])),
            Err(ProcessTopologyError::MemberMissing(pid)) if pid == child.id()
        ));
    }

    /// A shell that [`run_top`] turns into `top`, a setuid program, which macOS
    /// lets only root read.
    #[cfg(target_os = "macos")]
    fn shell_before_top() -> std::process::Child {
        std::process::Command::new("/bin/sh")
            .args(["-c", "read -r _; exec /usr/bin/top -l 0 -s 1 -n 1"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start the shell")
    }

    #[cfg(target_os = "macos")]
    fn run_top(shell: &mut std::process::Child) {
        drop(shell.stdin.take());

        while ProcessIdentity::read(shell.id()).is_ok() {
            assert!(shell.try_wait().expect("check the shell").is_none());
            std::thread::yield_now();
        }
    }

    /// Ends `top`, which stops at its next sample once nobody reads its output.
    #[cfg(target_os = "macos")]
    fn stop_top(mut top: std::process::Child) {
        drop(top.stdout.take());
        let _ = top.kill();
        top.wait().expect("reap top");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_member_that_cannot_be_read_is_reported_and_the_others_are_ended() {
        use std::os::unix::process::ExitStatusExt;

        let mut shell = shell_before_top();
        let mut other = idle_child();
        let [unreadable, readable] = [&shell, &other].map(|child| {
            ProcessIdentity::read(child.id())
                .expect("read a child")
                .expect("running child")
        });
        let topology = ProcessTopology {
            root: ProcessIdentity::current().expect("current identity"),
            processes: BTreeMap::from(
                [unreadable, readable].map(|child| (child.pid().get(), child)),
            ),
        };

        run_top(&mut shell);
        let refused = topology.signal_all(ProcessSignal::Kill);
        stop_top(shell);
        let ended = other.wait().expect("reap the other child");

        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(refused[0].identity(), unreadable);
        assert_eq!(ended.signal(), Some(libc::SIGKILL));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_child_that_cannot_be_read_keeps_no_other_child_out() {
        let mut shell = shell_before_top();
        let mut other = idle_child();
        let parents = process_census();

        run_top(&mut shell);
        let members = descendants(
            &parents,
            ProcessIdentity::current().expect("current identity"),
        );
        let unreadable = shell.id();
        stop_top(shell);
        other.kill().expect("stop the other child");
        other.wait().expect("reap the other child");

        assert!(members.contains_key(&other.id()));
        assert!(!members.contains_key(&unreadable));
    }

    /// `child` is listed below `parent`, but this process is the parent of both.
    #[cfg(unix)]
    #[test]
    fn a_process_with_another_parent_is_a_member_only_once_its_listed_parent_ended() {
        let mut parent = idle_child();
        let mut child = idle_child();
        let root = ProcessIdentity::current().expect("current identity");
        let parents = Parents::from([
            (root.pid().get(), None),
            (parent.id(), Some(root.pid().get())),
            (child.id(), Some(parent.id())),
        ]);
        let is_member = || descendants(&parents, root).contains_key(&child.id());

        let while_the_parent_runs = is_member();
        parent.kill().expect("stop the parent");
        // SAFETY: `siginfo_t` is plain data, for which all zeros is a value.
        let mut ended: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `ended` is writable, and `WNOWAIT` leaves the child unreaped.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                parent.id(),
                &mut ended,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        let before_it_is_reaped = is_member();
        parent.wait().expect("reap the parent");
        let after_it_is_reaped = is_member();
        child.kill().expect("stop the child");
        child.wait().expect("reap the child");

        assert_eq!(waited, 0);
        assert!(!while_the_parent_runs);
        assert!(before_it_is_reaped);
        assert!(after_it_is_reaped);
    }

    /// An ended process keeps its PID and its identity while a handle to it is
    /// open, as `sentinel`'s is here.
    #[cfg(windows)]
    #[test]
    fn a_windows_member_is_only_killed_and_an_ended_one_is_not_refused() {
        let mut sentinel = idle_child();
        let live = ProcessIdentity::read(sentinel.id())
            .expect("read sentinel identity")
            .expect("live sentinel");

        let terminate = signal_exact(live, ProcessSignal::Terminate).expect_err("terminate");

        assert_eq!(terminate.source.kind(), io::ErrorKind::Unsupported);
        assert!(live.is_current().expect("revalidate sentinel"));
        signal_exact(live, ProcessSignal::Kill).expect("kill sentinel");
        assert_eq!(sentinel.wait().expect("reap sentinel").code(), Some(1));
        signal_exact(live, ProcessSignal::Kill).expect("kill the ended sentinel");
    }

    #[test]
    fn topology_samples_the_current_tree() {
        let topology = ProcessTopology::capture(std::process::id(), &BTreeSet::new())
            .expect("capture current topology");
        let sample = topology
            .sample(&mut ProcessSampler::default())
            .expect("sample topology")
            .expect("current topology exists");

        assert!(sample.process_count >= 1);
        assert!(sample.rss_bytes > 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_and_refresh_keep_process_leaders_but_exclude_held_threads() {
        use std::process::Command;
        use std::sync::mpsc;

        fn held_thread() -> (u32, mpsc::Sender<()>, std::thread::JoinHandle<()>) {
            let (tid_sender, tid_receiver) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                // SAFETY: gettid has no preconditions and only reads the caller's identity.
                let tid = unsafe { libc::gettid() };
                tid_sender
                    .send(u32::try_from(tid).expect("positive thread id"))
                    .expect("publish thread id");
                released.recv().expect("wait for thread release");
            });
            let tid = tid_receiver.recv().expect("held thread id");

            (tid, release, handle)
        }

        let mut captured_child = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn captured child");
        let (captured_tid, release_captured, captured_thread) = held_thread();
        let capture = ProcessTopology::capture(std::process::id(), &BTreeSet::new());
        release_captured.send(()).expect("release captured thread");
        captured_thread.join().expect("join captured thread");
        captured_child.kill().expect("stop captured child");
        captured_child.wait().expect("reap captured child");
        let mut topology = capture.expect("capture process-only topology");

        assert!(topology.contains_captured(captured_child.id()));
        assert!(!topology.contains_captured(captured_tid));

        let mut refreshed_child = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn refreshed child");
        let (refreshed_tid, release_refreshed, refreshed_thread) = held_thread();
        let refresh = topology.refresh_descendants();
        release_refreshed
            .send(())
            .expect("release refreshed thread");
        refreshed_thread.join().expect("join refreshed thread");
        refreshed_child.kill().expect("stop refreshed child");
        refreshed_child.wait().expect("reap refreshed child");
        refresh.expect("refresh process-only topology");

        assert!(topology.contains_captured(refreshed_child.id()));
        assert!(!topology.contains_captured(refreshed_tid));
    }
}
