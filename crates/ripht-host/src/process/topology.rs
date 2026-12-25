use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;

use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

use super::{
    ProcessIdentity, ProcessIdentityError, ProcessSample, ProcessSampler, descendant_pids,
};

/// A portable signal that Ripht may deliver to an exact owned process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessSignal {
    /// Ask the process to stop cleanly.
    Terminate,
    /// Ask a native service to begin its graceful drain.
    Urgent,
    /// Stop the process immediately.
    Kill,
}

/// An exact process that refused a requested signal.
#[derive(Debug)]
pub struct ProcessSignalError {
    identity: ProcessIdentity,
    signal: ProcessSignal,
    source: io::Error,
}

impl ProcessSignalError {
    /// Returns the exact identity that refused the signal.
    pub fn identity(&self) -> ProcessIdentity {
        self.identity
    }

    /// Returns the requested signal.
    pub fn signal(&self) -> ProcessSignal {
        self.signal
    }
}

impl fmt::Display for ProcessSignalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "exact process {} refused {:?}: {}",
            self.identity, self.signal, self.source
        )
    }
}

impl std::error::Error for ProcessSignalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Why an owned process topology could not be captured or refreshed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ProcessTopologyError {
    /// The root process no longer exists.
    RootMissing(u32),
    /// An advertised process does not descend from the root.
    NotDescendant {
        /// Root process whose ownership was asserted.
        root_pid: u32,
        /// Advertised process outside the root's tree.
        pid: u32,
    },
    /// Two topology views do not describe the same exact root process.
    RootMismatch {
        /// Root already owned by the receiving topology.
        expected: ProcessIdentity,
        /// Root carried by the topology being merged.
        actual: ProcessIdentity,
    },
    /// An advertised process disappeared during capture.
    MemberMissing(u32),
    /// Exact process identity was unavailable.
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
            Self::RootMismatch { expected, actual } => {
                write!(
                    formatter,
                    "topology root {actual} does not match {expected}"
                )
            }
            Self::MemberMissing(pid) => {
                write!(formatter, "owned process {pid} is no longer running")
            }
            Self::Identity(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ProcessTopologyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Identity(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ProcessIdentityError> for ProcessTopologyError {
    fn from(error: ProcessIdentityError) -> Self {
        Self::Identity(error)
    }
}

/// Exact identities belonging to one observed process tree.
///
/// The topology is evidence, not a broad PID selector. Every member is checked
/// against its start token again before it is returned or signaled.
#[derive(Clone, Debug)]
pub struct ProcessTopology {
    root: ProcessIdentity,
    processes: BTreeMap<u32, ProcessIdentity>,
}

impl ProcessTopology {
    /// Captures a root tree and validates every advertised PID as its descendant.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership or identity error when the census cannot prove
    /// the requested topology.
    pub fn capture(
        root_pid: u32,
        advertised: &BTreeSet<u32>,
    ) -> Result<Self, ProcessTopologyError> {
        let system = process_census();
        let owned = descendant_pids(&system, root_pid);
        let root =
            ProcessIdentity::read(root_pid)?.ok_or(ProcessTopologyError::RootMissing(root_pid))?;

        if let Some(pid) = advertised.iter().find(|pid| !owned.contains(pid)) {
            return Err(ProcessTopologyError::NotDescendant {
                root_pid,
                pid: *pid,
            });
        }

        let mut topology = Self {
            root,
            processes: BTreeMap::new(),
        };
        for pid in advertised {
            let identity =
                ProcessIdentity::read(*pid)?.ok_or(ProcessTopologyError::MemberMissing(*pid))?;
            topology.processes.insert(*pid, identity);
        }
        topology.merge_descendants(&system, root_pid)?;

        Ok(topology)
    }

    /// Captures the root and every descendant visible in one census.
    ///
    /// # Errors
    ///
    /// Returns an exact-identity error when a visible process cannot be identified.
    pub fn capture_descendants(root_pid: u32) -> Result<Self, ProcessTopologyError> {
        Self::capture(root_pid, &BTreeSet::new())
    }

    /// Returns the exact root identity.
    pub fn root(&self) -> ProcessIdentity {
        self.root
    }

    /// Reports whether a PID was captured as part of this topology.
    pub fn contains_captured(&self, pid: u32) -> bool {
        self.processes.contains_key(&pid)
    }

    /// Reports whether a captured PID still names its exact process.
    ///
    /// # Errors
    ///
    /// Returns an inspection error rather than treating uncertainty as exit.
    pub fn contains(&self, pid: u32) -> Result<bool, ProcessTopologyError> {
        let Some(identity) = self.processes.get(&pid) else {
            return Ok(false);
        };

        identity.is_current().map_err(Into::into)
    }

    /// Merges identities captured by another view of the same root process.
    ///
    /// # Errors
    ///
    /// Refuses topologies with different exact root identities.
    pub fn merge(&mut self, other: Self) -> Result<(), ProcessTopologyError> {
        if self.root != other.root {
            return Err(ProcessTopologyError::RootMismatch {
                expected: self.root,
                actual: other.root,
            });
        }
        self.processes.extend(other.processes);

        Ok(())
    }

    /// Adds descendants that appeared after the original capture.
    ///
    /// # Errors
    ///
    /// Returns an exact-identity error when a visible process cannot be identified.
    pub fn refresh_descendants(&mut self) -> Result<(), ProcessTopologyError> {
        let system = process_census();
        self.merge_descendants(&system, self.root.pid().get())
    }

    /// Returns members whose PID still carries the captured start token.
    ///
    /// # Errors
    ///
    /// Returns an inspection error instead of treating uncertainty as exit.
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

    /// Samples the current root tree through a reusable sampler.
    ///
    /// # Errors
    ///
    /// Returns an identity error rather than sampling a reused root PID.
    pub fn sample(
        &self,
        sampler: &mut ProcessSampler,
    ) -> Result<Option<ProcessSample>, ProcessTopologyError> {
        sampler.sample_tree(self.root).map_err(Into::into)
    }

    /// Delivers a signal to every still-matching identity.
    ///
    /// Every attempted member is independent; all failures are returned so a
    /// caller can continue its teardown ladder without losing evidence.
    pub fn signal_all(
        &self,
        signal: ProcessSignal,
    ) -> Result<Vec<ProcessSignalError>, ProcessTopologyError> {
        Ok(self
            .matching()?
            .into_iter()
            .filter_map(|identity| signal_exact(identity, signal).err())
            .collect())
    }

    fn merge_descendants(
        &mut self,
        system: &System,
        root_pid: u32,
    ) -> Result<(), ProcessTopologyError> {
        for pid in descendant_pids(system, root_pid) {
            if pid == root_pid {
                self.processes.insert(pid, self.root);
                continue;
            }
            if let Some(identity) = ProcessIdentity::read(pid)? {
                self.processes.insert(pid, identity);
            }
        }

        Ok(())
    }
}

fn process_census() -> System {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );
    system
}

#[cfg(unix)]
pub(super) fn signal_exact(
    identity: ProcessIdentity,
    signal: ProcessSignal,
) -> Result<(), ProcessSignalError> {
    if !identity.is_current().map_err(|error| ProcessSignalError {
        identity,
        signal,
        source: io::Error::other(error),
    })? {
        return Ok(());
    }

    let native = match signal {
        ProcessSignal::Terminate => libc::SIGTERM,
        ProcessSignal::Urgent => libc::SIGURG,
        ProcessSignal::Kill => libc::SIGKILL,
    };
    // SAFETY: the PID is coupled to a start token and revalidated in this call.
    let result = unsafe { libc::kill(identity.pid().get() as libc::pid_t, native) };
    let error = io::Error::last_os_error();
    if result == 0 || error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(ProcessSignalError {
            identity,
            signal,
            source: error,
        })
    }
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

    #[test]
    fn current_process_is_a_one_member_topology() {
        let topology = ProcessTopology::capture_descendants(std::process::id())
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
            ProcessTopology::capture_descendants(u32::MAX),
            Err(ProcessTopologyError::RootMissing(u32::MAX))
        ));
    }

    /// A retained member is evidence about one process instance, not a claim on
    /// its PID. Worker teardown signals members long after they were recorded,
    /// so a PID the operating system has since handed to something else must
    /// come back refused rather than killed.
    #[test]
    fn a_recycled_member_identifier_is_never_signaled() {
        #[cfg(unix)]
        let mut sentinel = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sentinel");
        // `pause` waits on its piped stdin until the sentinel is killed.
        #[cfg(windows)]
        let mut sentinel = std::process::Command::new("cmd")
            .args(["/d", "/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn sentinel");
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

        let refused = topology
            .signal_all(ProcessSignal::Kill)
            .expect("signal a recycled member");

        assert!(refused.is_empty());
        assert!(live.is_current().expect("revalidate sentinel"));
        sentinel.kill().expect("stop sentinel");
        sentinel.wait().expect("reap sentinel");
    }

    /// Worker teardown kills its remembered tree while the worker's own handle
    /// is still open, so an ended member is still visible with its identity.
    #[cfg(windows)]
    #[test]
    fn a_windows_member_is_only_killed_and_an_ended_one_is_not_refused() {
        let mut sentinel = std::process::Command::new("cmd")
            .args(["/d", "/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn sentinel");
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
        let topology = ProcessTopology::capture_descendants(std::process::id())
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
        let capture = ProcessTopology::capture_descendants(std::process::id());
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
