//! Identify processes safely across PID reuse, sample CPU and memory usage,
//! launch owned child processes, and wait on OS process events.
//!
//! Operating systems recycle numeric PIDs after a process exits. Relying on a
//! bare PID risks signaling or inspecting a completely unrelated process that
//! happened to reuse the same number. This module solves that problem by
//! pairing every PID with the OS start token in [`ProcessIdentity`] and
//! re-checking both before reading metrics or delivering signals.
//!
//! Key building blocks:
//!
//! - [`ProcessIdentity`]: reuse-safe `(pid, start_token)` pair for one live
//!   process instance.
//! - [`ProcessSampler`] and [`ProcessSample`]: measure resident memory,
//!   virtual memory, process count, and CPU usage across a process and all of
//!   its descendants.
//! - [`ProcessTopology`] and [`ProcessSignal`]: capture a process tree's exact
//!   member identities and deliver portable signals only to members that still
//!   match.
//! - On Unix, `OwnedProcessRegistry` spawns children in their own session,
//!   captures bounded stdout/stderr transcripts, and reports the result of
//!   cleaning up the process group; `failure_conduit` provides a private datagram
//!   channel for child failure reporting.
//! - On Linux and macOS, `events` waits synchronously on kernel-backed wake
//!   channels, `SIGINT`/`SIGTERM`, exact process exits, and deadlines, while
//!   `capabilities` exposes those primitives to PHP callbacks via opaque string
//!   handles.
//!
//! # Example: sampling the current process tree
//!
//! ```rust
//! use ripht_host::process::{ProcessIdentity, ProcessSampler};
//!
//! let me = ProcessIdentity::current()?;
//! let mut sampler = ProcessSampler::default();
//!
//! if let Some(sample) = sampler.sample_tree(me)? {
//!     assert!(sample.process_count >= 1);
//!     assert!(sample.rss_bytes > 0);
//! }
//! # Ok::<(), ripht_host::process::ProcessIdentityError>(())
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::num::NonZeroU32;

#[cfg(unix)]
use sysinfo::ProcessStatus;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod capabilities;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod events;
#[cfg(unix)]
pub mod failure_conduit;
#[cfg(unix)]
pub(crate) mod inheritance;
#[cfg(unix)]
mod registry;
mod topology;

#[cfg(unix)]
pub(crate) use registry::{FailedLaunch, RetainedCleanup};
#[cfg(unix)]
pub use registry::{
    OwnedProcessRegistry, ProcessLaunch, ProcessLaunchSpec, ProcessOutputActivity,
    ProcessOutputBatch, ProcessOutputLine, ProcessOutputStream, ProcessOutputTerminator,
    ProcessRegistryError, ProcessSignalOutcome, ProcessWait,
};
pub use topology::{ProcessSignal, ProcessSignalError, ProcessTopology, ProcessTopologyError};

/// Serializes this process's handle-list spawns.
///
/// A handle listed in `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` must be inheritable
/// while `CreateProcessW` runs, and a spawn without a list that runs at that
/// moment inherits it too. Every Ripht spawner that lists handles holds this
/// guard from marking them inheritable until it clears them again.
#[cfg(windows)]
#[doc(hidden)]
pub fn lock_spawns() -> std::sync::MutexGuard<'static, ()> {
    // The lock mirrors the process's one handle table, which every spawn
    // inherits from.
    static SPAWNS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    SPAWNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Process-directed Unix signal observed by a process-event waiter.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ObservedSignal {
    /// Interrupt signal (`SIGINT`, such as Ctrl-C).
    Interrupt,
    /// Graceful termination signal (`SIGTERM`).
    Terminate,
}

/// Reuse-safe identifier for one specific operating-system process instance.
///
/// Combines a nonzero PID with the opaque start token reported by the OS. Two
/// `ProcessIdentity` values compare equal (`==`) only when both their PID and
/// start token match (parent PID is ignored because processes can be reparented
/// to init).
///
/// Call [`ProcessIdentity::is_current`] before acting on a stored identity to
/// verify the original process is still alive and its PID has not been reused.
///
/// # Example
///
/// ```rust
/// use ripht_host::process::ProcessIdentity;
///
/// let me = ProcessIdentity::current()?;
/// assert_eq!(me.pid().get(), std::process::id());
/// assert!(me.is_current()?);
/// # Ok::<(), ripht_host::process::ProcessIdentityError>(())
/// ```
#[derive(Clone, Copy, Debug)]
pub struct ProcessIdentity {
    pid: NonZeroU32,
    parent: Option<NonZeroU32>,
    start_token: u64,
}

impl PartialEq for ProcessIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.pid == other.pid && self.start_token == other.start_token
    }
}

impl Eq for ProcessIdentity {}

impl Hash for ProcessIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.pid.hash(state);
        self.start_token.hash(state);
    }
}

impl ProcessIdentity {
    /// Looks up the live process at `pid` and returns its [`ProcessIdentity`],
    /// or `Ok(None)` if no process with that PID currently exists.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessIdentityError::InvalidPid`] if `pid == 0`,
    /// [`ProcessIdentityError::IdentityUnavailable`] if the OS cannot supply a
    /// start token for `pid`, or [`ProcessIdentityError::Inspect`] if the
    /// process could not be queried.
    pub fn read(pid: u32) -> Result<Option<Self>, ProcessIdentityError> {
        let pid = NonZeroU32::new(pid).ok_or(ProcessIdentityError::InvalidPid(pid))?;
        let info = match processkit::process_info(pid.get()) {
            Ok(Some(info)) => info,
            Ok(None) => return Ok(None),
            // The process ended between opening its `/proc` entry and reading it.
            #[cfg(target_os = "linux")]
            Err(error)
                if matches!(
                    error.reason(),
                    processkit::ErrorReason::Io(source)
                        if source.raw_os_error() == Some(libc::ESRCH)
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(ProcessIdentityError::Inspect(error.to_string())),
        };
        let start_token = info
            .start_time()
            .ok_or(ProcessIdentityError::IdentityUnavailable(pid.get()))?;

        Ok(Some(Self {
            pid,
            parent: info.ppid().and_then(NonZeroU32::new),
            start_token,
        }))
    }

    /// Reconstructs a [`ProcessIdentity`] from a previously recorded `pid` and
    /// `start_token` (for example, values read from IPC or a log record).
    ///
    /// Does not check whether the process is still running and grants no
    /// permission on its own; call [`Self::is_current`] or pass it to an
    /// owning registry to verify it.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessIdentityError::InvalidPid`] if `pid == 0`.
    pub fn from_start_token(pid: u32, start_token: u64) -> Result<Self, ProcessIdentityError> {
        let pid = NonZeroU32::new(pid).ok_or(ProcessIdentityError::InvalidPid(pid))?;

        Ok(Self {
            pid,
            parent: None,
            start_token,
        })
    }

    /// Returns the [`ProcessIdentity`] of the currently executing process.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::read`], or
    /// [`ProcessIdentityError::CurrentProcessMissing`] if the OS did not
    /// return an entry for [`std::process::id`].
    pub fn current() -> Result<Self, ProcessIdentityError> {
        Self::read(std::process::id())?.ok_or(ProcessIdentityError::CurrentProcessMissing)
    }

    /// Returns the nonzero numeric PID.
    pub fn pid(self) -> NonZeroU32 {
        self.pid
    }

    /// Returns the parent PID observed when this identity was read, if
    /// available.
    pub fn parent(self) -> Option<NonZeroU32> {
        self.parent
    }

    /// Returns the opaque OS start token used to detect PID reuse.
    ///
    /// Treat this value as an opaque equality key rather than a wall-clock
    /// timestamp; its units and epoch vary by operating system.
    pub fn start_token(self) -> u64 {
        self.start_token
    }

    /// Checks whether the OS process table still contains this exact process
    /// instance (matching both PID and start token).
    ///
    /// Returns `Ok(false)` if the process has exited or its PID was reused by
    /// a different process.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessIdentityError`] if the OS could not be queried, rather
    /// than misreporting an inspection error as process exit.
    pub fn is_current(self) -> Result<bool, ProcessIdentityError> {
        Ok(Self::read(self.pid.get())?.is_some_and(|current| {
            current.pid == self.pid && current.start_token == self.start_token
        }))
    }

    /// The process `read` found, if this process started it.
    ///
    /// The parent PID alone does not prove that: it can be the PID of an ended
    /// process, whose children all started before this one. A process that
    /// Windows protects cannot be read, and is no child of this one.
    #[cfg(any(windows, test))]
    fn own_child(self, read: Result<Option<Self>, ProcessIdentityError>) -> Option<Self> {
        read.ok()
            .flatten()
            .filter(|child| child.parent == Some(self.pid) && child.start_token >= self.start_token)
    }
}

impl fmt::Display for ProcessIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}@{}", self.pid, self.start_token)
    }
}

/// Error returned when reading or validating a [`ProcessIdentity`].
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProcessIdentityError {
    /// Passed `0`, which is never a valid process identifier.
    InvalidPid(u32),
    /// The OS process table did not contain the calling process.
    CurrentProcessMissing,
    /// The process exists, but the OS did not provide a reuse-safe start token.
    IdentityUnavailable(u32),
    /// Querying the OS process table failed (for example, due to permissions).
    Inspect(String),
}

impl fmt::Display for ProcessIdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPid(pid) => write!(formatter, "{pid} is not a process id"),
            Self::CurrentProcessMissing => {
                formatter.write_str("the current process was absent from the process table")
            }
            Self::IdentityUnavailable(pid) => write!(
                formatter,
                "process {pid} has no reuse-safe start token on this platform"
            ),
            Self::Inspect(reason) => write!(formatter, "could not inspect process: {reason}"),
        }
    }
}

impl std::error::Error for ProcessIdentityError {}

/// Aggregated memory, CPU, and process count for one [`ProcessIdentity`] and
/// all of its live child processes, returned by [`ProcessSampler::sample_tree`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProcessSample {
    /// Total number of processes in the tree (the root plus its descendants,
    /// excluding individual OS threads).
    pub process_count: usize,
    /// Combined resident set size (physical RAM) in bytes across the tree.
    pub rss_bytes: u64,
    /// Combined virtual memory size in bytes across the tree.
    pub virtual_bytes: u64,
    /// Combined CPU percentage across the tree since the previous refresh of
    /// the [`ProcessSampler`].
    ///
    /// Can exceed `100.0` on multi-core machines and is typically `0.0` on the
    /// very first sample because CPU usage is computed as a delta between two
    /// refreshes.
    pub cpu_percent: f64,
}

/// Reusable sampler that measures memory and CPU usage for a process and its
/// descendants.
///
/// Keep one `ProcessSampler` alive across periodic reads so CPU percentages can
/// be calculated from the delta between successive refreshes.
///
/// # Example
///
/// ```rust
/// use ripht_host::process::{ProcessIdentity, ProcessSampler};
///
/// let identity = ProcessIdentity::current()?;
/// let mut sampler = ProcessSampler::default();
///
/// let first = sampler.sample_tree(identity)?.expect("current process exists");
/// assert!(first.process_count >= 1);
/// assert!(first.rss_bytes > 0);
/// # Ok::<(), ripht_host::process::ProcessIdentityError>(())
/// ```
pub struct ProcessSampler {
    system: System,
}

impl Default for ProcessSampler {
    fn default() -> Self {
        Self {
            system: System::new(),
        }
    }
}

impl ProcessSampler {
    /// Measures `identity` together with every live descendant process found
    /// in the same process-table scan.
    ///
    /// Validates `identity` both before and after scanning so a PID reused
    /// mid-scan returns `Ok(None)` instead of mixing another process's metrics.
    /// Individual OS threads on Linux are excluded from `process_count`.
    /// On Windows, so is a process that started before its parent or cannot be
    /// read (see [`ProcessTopology`]).
    ///
    /// # Errors
    ///
    /// Returns [`ProcessIdentityError`] if `identity` cannot be revalidated.
    pub fn sample_tree(
        &mut self,
        identity: ProcessIdentity,
    ) -> Result<Option<ProcessSample>, ProcessIdentityError> {
        if !identity.is_current()? {
            return Ok(None);
        }

        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_memory()
                .with_cpu()
                .without_tasks(),
        );

        let members = descendant_pids(&parents(&self.system), identity);
        if members.is_empty() {
            return Ok(None);
        }

        let mut sample = ProcessSample {
            process_count: members.len(),
            ..ProcessSample::default()
        };
        for pid in members {
            let Some(process) = self.system.process(Pid::from_u32(pid)) else {
                continue;
            };
            sample.rss_bytes = sample.rss_bytes.saturating_add(process.memory());
            sample.virtual_bytes = sample
                .virtual_bytes
                .saturating_add(process.virtual_memory());
            sample.cpu_percent += f64::from(process.cpu_usage());
        }

        // The root may have exited between exact revalidation and the census.
        if !identity.is_current()? {
            return Ok(None);
        }

        Ok(Some(sample))
    }
}

/// Every process with the PID it names as its parent's, by its own PID.
type Parents = BTreeMap<u32, Option<u32>>;

/// The PIDs of `root` and of every process below it, or none when `parents` does
/// not hold `root`.
#[cfg(unix)]
fn descendant_pids(parents: &Parents, root: ProcessIdentity) -> BTreeSet<u32> {
    family(root.pid.get(), (), parents, |(), _| Some(()))
        .into_keys()
        .collect()
}

#[cfg(windows)]
fn descendant_pids(parents: &Parents, root: ProcessIdentity) -> BTreeSet<u32> {
    descendants(parents, root).into_keys().collect()
}

/// `root` and every process below it that can be read. The processes below one
/// that ended or became unreadable after it was listed still belong to `root`.
/// macOS lists a running setuid program without a parent, so what it started is
/// not found.
///
/// A process with another parent than the listed one took the PID of a member
/// that ended. If the listed parent ended, it is the member itself, which got a
/// new parent.
#[cfg(unix)]
fn descendants(parents: &Parents, root: ProcessIdentity) -> BTreeMap<u32, ProcessIdentity> {
    let mut members = BTreeMap::new();

    for pid in descendant_pids(parents, root) {
        let Ok(Some(process)) = ProcessIdentity::read(pid) else {
            continue;
        };
        let listed_parent = parents.get(&pid).copied().flatten();

        if process.parent.map(NonZeroU32::get) == listed_parent
            || listed_parent.is_some_and(has_ended)
        {
            members.insert(pid, process);
        }
    }

    // Another process can have the root's PID by now.
    members.insert(root.pid.get(), root);
    members
}

/// Whether no process has `pid`, or only one that ended and is not reaped yet.
#[cfg(unix)]
fn has_ended(pid: u32) -> bool {
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );

    system
        .process(pid)
        .is_none_or(|process| process.status() == ProcessStatus::Zombie)
}

/// Windows never changes the parent PID of a process, and gives the PID of an
/// ended parent to a new process, so every parent is checked. The identities
/// are the ones that were checked: a process that takes a member's PID later
/// has another one.
#[cfg(windows)]
fn descendants(parents: &Parents, root: ProcessIdentity) -> BTreeMap<u32, ProcessIdentity> {
    family(root.pid.get(), root, parents, |parent, pid| {
        parent.own_child(ProcessIdentity::read(pid))
    })
}

/// The processes `system` holds, without Linux threads.
fn parents(system: &System) -> Parents {
    system
        .processes()
        .values()
        .filter(|process| process.thread_kind().is_none())
        .map(|process| (process.pid().as_u32(), process.parent().map(Pid::as_u32)))
        .collect()
}

/// `root` and every process below it, each with what `join` returned for it, or
/// none when `parents` does not hold `root`.
///
/// `join` gets a member and the PID of a process that names it as its parent,
/// and leaves that process out by returning `None`.
fn family<M: Copy>(
    root_pid: u32,
    root: M,
    parents: &Parents,
    join: impl Fn(M, u32) -> Option<M>,
) -> BTreeMap<u32, M> {
    let mut family = BTreeMap::new();
    if !parents.contains_key(&root_pid) {
        return family;
    }

    let mut unvisited = vec![(root_pid, root)];
    while let Some((pid, member)) = unvisited.pop() {
        family.insert(pid, member);

        for (child, parent) in parents {
            if *parent == Some(pid)
                && !family.contains_key(child)
                && let Some(joined) = join(member, *child)
            {
                unvisited.push((*child, joined));
            }
        }
    }

    family
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_identity_is_exact_and_displayable() {
        let identity = ProcessIdentity::current().expect("current process identity");

        assert_eq!(identity.pid().get(), std::process::id());
        assert!(identity.is_current().expect("revalidate current identity"));
        assert!(
            identity
                .to_string()
                .starts_with(&format!("{}@", std::process::id()))
        );
    }

    #[test]
    fn zero_is_not_a_process_identity() {
        assert_eq!(
            ProcessIdentity::read(0),
            Err(ProcessIdentityError::InvalidPid(0))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_ends_during_the_lookup_is_gone() {
        for _ in 0..500 {
            let mut child = std::process::Command::new("true")
                .spawn()
                .expect("start a child");
            let pid = child.id();
            let reaper = std::thread::spawn(move || child.wait());

            while ProcessIdentity::read(pid)
                .expect("look up an ending process")
                .is_some()
            {}

            reaper
                .join()
                .expect("the reaper ends")
                .expect("reap the child");
        }
    }

    #[test]
    fn changed_start_token_models_pid_reuse() {
        let current = ProcessIdentity::current().expect("current process identity");
        let stale = ProcessIdentity {
            start_token: current.start_token.wrapping_add(1),
            ..current
        };

        assert!(!stale.is_current().expect("compare stale identity"));
    }

    #[test]
    fn parent_metadata_does_not_change_process_identity() {
        let current = ProcessIdentity::current().expect("current process identity");
        let reparented = ProcessIdentity {
            parent: NonZeroU32::new(1),
            ..current
        };

        assert_eq!(reparented, current);
    }

    #[test]
    fn sampler_reads_only_a_revalidated_tree() {
        let identity = ProcessIdentity::current().expect("current process identity");
        let sample = ProcessSampler::default()
            .sample_tree(identity)
            .expect("sample current tree")
            .expect("current tree exists");

        assert!(sample.process_count >= 1);
        assert!(sample.rss_bytes > 0);
    }

    /// The PIDs of the family of process 10, which started at 100, among
    /// `others`: each a PID, its parent's PID and its start, or `None` for a
    /// start that cannot be read.
    fn family_of_ten(others: &[(u32, u32, Option<u64>)]) -> Vec<u32> {
        let identity = |pid, parent, start_token| ProcessIdentity {
            pid: NonZeroU32::new(pid).expect("nonzero PID"),
            parent: NonZeroU32::new(parent),
            start_token,
        };
        let parents = [(10, Some(1))]
            .into_iter()
            .chain(others.iter().map(|(pid, parent, _)| (*pid, Some(*parent))))
            .collect();
        let read = |pid| {
            let (_, parent, start) = others
                .iter()
                .find(|(other, ..)| *other == pid)
                .expect("a listed process");

            start
                .map(|start| Some(identity(pid, *parent, start)))
                .ok_or_else(|| ProcessIdentityError::Inspect("access denied".to_string()))
        };

        family(10, identity(10, 1, 100), &parents, |parent, pid| {
            parent.own_child(read(pid))
        })
        .into_keys()
        .collect()
    }

    #[test]
    fn a_family_holds_every_process_below_its_root() {
        let family = family_of_ten(&[
            (20, 10, Some(100)),
            (30, 20, Some(120)),
            (40, 30, Some(130)),
            (50, 1, Some(140)),
        ]);

        assert_eq!(family, [10, 20, 30, 40]);
    }

    /// Process 10 and process 30 each got the PID of an ended process whose
    /// children still run.
    #[test]
    fn a_process_older_than_its_parent_belongs_to_an_ended_one() {
        let family = family_of_ten(&[
            (20, 10, Some(99)),
            (21, 20, Some(150)),
            (30, 10, Some(120)),
            (31, 30, Some(119)),
            (32, 31, Some(150)),
        ]);

        assert_eq!(family, [10, 30]);
    }

    #[test]
    fn a_process_that_cannot_be_read_is_no_child() {
        let family = family_of_ten(&[(20, 10, None), (21, 20, Some(150)), (30, 10, Some(120))]);

        assert_eq!(family, [10, 30]);
    }

    /// Process 1 and process 10 name each other as their parent, which reused
    /// PIDs allow.
    #[test]
    fn a_circle_of_parents_ends_the_walk() {
        assert_eq!(family_of_ten(&[(1, 10, Some(100))]), [1, 10]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sampler_counts_a_multithreaded_child_as_one_process() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};

        let mut child = Command::new(std::env::current_exe().expect("current test executable"))
            .args([
                "--ignored",
                "--exact",
                "process::tests::linux_multithreaded_process_fixture",
                "--nocapture",
            ])
            .env("RIPHT_MULTITHREADED_PROCESS_FIXTURE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn multithreaded process fixture");
        let mut stdout = BufReader::new(child.stdout.take().expect("fixture stdout"));
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(stdout.read_line(&mut line).expect("read fixture output"), 0);
            if line.contains("ripht-multithreaded-process-ready") {
                break;
            }
        }

        let identity = ProcessIdentity::read(child.id())
            .expect("read fixture identity")
            .expect("live fixture identity");
        let sample = ProcessSampler::default().sample_tree(identity);
        child
            .stdin
            .take()
            .expect("fixture stdin")
            .write_all(b"\n")
            .expect("release fixture");
        let status = child.wait().expect("wait for fixture");

        assert!(status.success());
        assert_eq!(
            sample
                .expect("sample multithreaded fixture")
                .expect("fixture tree exists")
                .process_count,
            1
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "subprocess fixture for the sampler's Linux thread census"]
    fn linux_multithreaded_process_fixture() {
        use std::io::{Read, Write};
        use std::sync::mpsc;
        use std::time::Duration;

        if std::env::var_os("RIPHT_MULTITHREADED_PROCESS_FIXTURE").is_none() {
            return;
        }

        let (ready, started) = mpsc::channel();
        for _ in 0..8 {
            let ready = ready.clone();
            std::thread::spawn(move || {
                ready.send(()).expect("publish fixture thread readiness");
                std::thread::sleep(Duration::from_secs(30));
            });
        }
        drop(ready);
        for _ in 0..8 {
            started.recv().expect("fixture thread readiness");
        }
        println!("ripht-multithreaded-process-ready");
        std::io::stdout().flush().expect("flush fixture readiness");
        std::io::stdin()
            .read_exact(&mut [0])
            .expect("wait for fixture release");
    }
}
