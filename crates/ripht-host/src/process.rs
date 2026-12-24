//! Exact process identity and resource observation.
//!
//! A PID is display data, not authority. [`ProcessIdentity`] couples it to the
//! opaque start token reported by the operating system, and every later read
//! revalidates that pair before returning facts about the process tree.

use std::collections::BTreeSet;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::num::NonZeroU32;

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
pub(crate) use registry::RetainedCleanup;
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

/// One process-directed signal observed by a process-event waiter.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ObservedSignal {
    /// An interrupt request (`SIGINT`).
    Interrupt,
    /// A graceful termination request (`SIGTERM`).
    Terminate,
}

/// One exact operating-system process instance.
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
    /// Reads an exact identity for a live PID.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessIdentityError::InvalidPid`] for zero,
    /// [`ProcessIdentityError::IdentityUnavailable`] when the platform cannot
    /// supply a reuse-safe start token, or [`ProcessIdentityError::Inspect`]
    /// when the process may exist but cannot be inspected.
    pub fn read(pid: u32) -> Result<Option<Self>, ProcessIdentityError> {
        let pid = NonZeroU32::new(pid).ok_or(ProcessIdentityError::InvalidPid(pid))?;
        let Some(info) = processkit::process_info(pid.get())
            .map_err(|error| ProcessIdentityError::Inspect(error.to_string()))?
        else {
            return Ok(None);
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

    /// Reconstitutes an observed PID/start-token pair for an exact operation.
    ///
    /// This value grants no authority by itself. An owning registry still
    /// matches the complete identity before touching process state.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessIdentityError::InvalidPid`] for zero.
    pub fn from_start_token(pid: u32, start_token: u64) -> Result<Self, ProcessIdentityError> {
        let pid = NonZeroU32::new(pid).ok_or(ProcessIdentityError::InvalidPid(pid))?;

        Ok(Self {
            pid,
            parent: None,
            start_token,
        })
    }

    /// Reads the current process's exact identity.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::read`], plus
    /// [`ProcessIdentityError::CurrentProcessMissing`] if the operating system
    /// cannot find the calling process.
    pub fn current() -> Result<Self, ProcessIdentityError> {
        Self::read(std::process::id())?.ok_or(ProcessIdentityError::CurrentProcessMissing)
    }

    /// Returns the observed PID.
    pub fn pid(self) -> NonZeroU32 {
        self.pid
    }

    /// Returns the observed parent PID when the platform supplied one.
    pub fn parent(self) -> Option<NonZeroU32> {
        self.parent
    }

    /// Returns the opaque platform start token used only for equality.
    pub fn start_token(self) -> u64 {
        self.start_token
    }

    /// Reports whether the PID still names this exact process instance.
    ///
    /// # Errors
    ///
    /// Returns an inspection or identity-availability error rather than
    /// treating uncertainty as process exit.
    pub fn is_current(self) -> Result<bool, ProcessIdentityError> {
        Ok(Self::read(self.pid.get())?.is_some_and(|current| {
            current.pid == self.pid && current.start_token == self.start_token
        }))
    }
}

impl fmt::Display for ProcessIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}@{}", self.pid, self.start_token)
    }
}

/// Why exact process identity or sampling was unavailable.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProcessIdentityError {
    /// Zero is not a process identifier.
    InvalidPid(u32),
    /// The current process was unexpectedly absent from the process table.
    CurrentProcessMissing,
    /// The platform found the process but supplied no reuse-safe start token.
    IdentityUnavailable(u32),
    /// The operating system could not inspect a process that may still exist.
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

/// One resource reading for an exact process and its current descendants.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProcessSample {
    /// Number of processes represented by this sample.
    pub process_count: usize,
    /// Resident memory in bytes.
    pub rss_bytes: u64,
    /// Virtual memory in bytes.
    pub virtual_bytes: u64,
    /// Combined processor utilization since the sampler's previous refresh.
    pub cpu_percent: f64,
}

/// Reusable process table for exact process-tree resource samples.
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
    /// Samples one exact process and every descendant visible in the same census.
    ///
    /// `Ok(None)` means the identity is gone or its PID was reused. The first CPU
    /// sample is normally zero because processor utilization is a delta between
    /// refreshes.
    ///
    /// # Errors
    ///
    /// Returns identity inspection failures without converting uncertainty into
    /// a false process-exit result.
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

        let members = descendant_pids(&self.system, identity.pid.get());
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

fn descendant_pids(system: &System, root_pid: u32) -> BTreeSet<u32> {
    let root = Pid::from_u32(root_pid);
    if system.process(root).is_none() {
        return BTreeSet::new();
    }

    let mut family = BTreeSet::from([root_pid]);
    let mut changed = true;
    while changed {
        changed = false;
        for process in system.processes().values() {
            let Some(parent) = process.parent().map(Pid::as_u32) else {
                continue;
            };
            let pid = process.pid().as_u32();
            if process.thread_kind().is_none() && family.contains(&parent) && family.insert(pid) {
                changed = true;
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
