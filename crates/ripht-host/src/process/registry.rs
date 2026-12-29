//! Unix child-process launcher, bounded stdout/stderr transcript capture, and
//! verified process-group teardown for [`OwnedProcessRegistry`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, watch};

use crate::child_output;

#[cfg(target_os = "macos")]
pub(super) use self::leader::pid_has_exited;
use self::leader::{Leader, Recipient};
use super::topology::signal_exact;
use super::{
    ProcessIdentity, ProcessIdentityError, ProcessSample, ProcessSampler, ProcessSignal,
    ProcessSignalError,
};

const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_TRANSCRIPT_LINES: usize = 10_000;
const MAX_TRANSCRIPT_BYTES: usize = 4 * 1024 * 1024;
const CAPTURE_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const CAPTURE_CANCEL_TIMEOUT: Duration = Duration::from_millis(250);

/// Builder describing how [`OwnedProcessRegistry::launch`] should start a child
/// process (executable, arguments, working directory, extra environment
/// variables, and whether to capture stdout/stderr).
///
/// [`fmt::Debug`] prints only environment variable *names* and omits their
/// values so secrets passed to children do not leak into logs.
#[derive(Clone)]
pub struct ProcessLaunchSpec {
    program: OsString,
    arguments: Vec<OsString>,
    directory: Option<PathBuf>,
    environment: BTreeMap<OsString, OsString>,
    capture_output: bool,
}

impl ProcessLaunchSpec {
    /// Starts a launch specification for `program` with no arguments, inherited
    /// working directory/environment, and output capture disabled.
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            arguments: Vec::new(),
            directory: None,
            environment: BTreeMap::new(),
            capture_output: false,
        }
    }

    /// Replaces the argument list passed to `program`.
    #[must_use]
    pub fn arguments<I, S>(mut self, arguments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.arguments = arguments.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the working directory in which the child process starts.
    #[must_use]
    pub fn current_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.directory = Some(directory.into());
        self
    }

    /// Sets or overrides one environment variable for the child process only.
    #[must_use]
    pub fn environment(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.environment.insert(name.into(), value.into());
        self
    }

    /// Adds or overrides multiple child-only environment variables.
    #[must_use]
    pub fn environments<I, K, V>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        for (name, value) in values {
            self.environment.insert(name.into(), value.into());
        }

        self
    }

    /// Enables or disables bounded stdout and stderr transcript capture
    /// (default: `false`, inheriting the parent's stdio).
    #[must_use]
    pub fn capture_output(mut self, capture: bool) -> Self {
        self.capture_output = capture;
        self
    }
}

impl fmt::Debug for ProcessLaunchSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessLaunchSpec")
            .field("program", &self.program)
            .field("arguments", &self.arguments)
            .field("directory", &self.directory)
            .field(
                "environment_keys",
                &self.environment.keys().collect::<Vec<_>>(),
            )
            .field("capture_output", &self.capture_output)
            .finish()
    }
}

/// Summary returned by [`OwnedProcessRegistry::launch`] for a newly started
/// child process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessLaunch {
    identity: ProcessIdentity,
}

impl ProcessLaunch {
    /// Returns the launched child's reuse-safe [`ProcessIdentity`].
    pub fn identity(self) -> ProcessIdentity {
        self.identity
    }
}

/// Identifies whether a [`ProcessOutputLine`] came from stdout or stderr.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessOutputStream {
    /// Child's standard output (`fd 1`).
    Stdout,
    /// Child's standard error (`fd 2`).
    Stderr,
}

/// Line ending (or chunk boundary) observed at the end of a
/// [`ProcessOutputLine`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessOutputTerminator {
    /// Stream reached EOF without a trailing newline or carriage return.
    None,
    /// Ended with a Unix line feed (`\n`).
    Lf,
    /// Ended with a bare carriage return (`\r`, such as progress-bar output).
    Cr,
    /// Ended with CRLF (`\r\n`).
    CrLf,
    /// Hit the 64 KiB per-record limit before seeing a line ending; remaining
    /// bytes continue in subsequent records.
    Chunk,
}

/// One captured output line (or 64 KiB chunk) from a child process launched
/// with [`ProcessLaunchSpec::capture_output`].
///
/// Raw bytes are preserved verbatim without forcing UTF-8 conversion, and the
/// original line terminator is stored separately in [`Self::terminator`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessOutputLine {
    sequence: u64,
    stream: ProcessOutputStream,
    elapsed: Duration,
    bytes: Vec<u8>,
    terminator: ProcessOutputTerminator,
}

impl ProcessOutputLine {
    /// Returns the 1-based monotonic capture sequence number for this child.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns whether this record came from stdout or stderr.
    pub fn stream(&self) -> ProcessOutputStream {
        self.stream
    }

    /// Returns how long after capture started this record was recorded.
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }

    /// Returns the captured bytes excluding the trailing line terminator.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the line ending or chunk boundary observed after
    /// [`Self::bytes`].
    pub fn terminator(&self) -> ProcessOutputTerminator {
        self.terminator
    }
}

/// Bounded slice of captured stdout/stderr records drained by
/// [`OwnedProcessRegistry::read_output`].
///
/// The internal transcript keeps up to 10,000 lines and 4 MiB per child;
/// [`Self::dropped`] reports how many lines were discarded if output outpaced
/// draining.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessOutputBatch {
    known: bool,
    captured: bool,
    lines: Vec<ProcessOutputLine>,
    dropped: u64,
    more: bool,
}

/// Notification sent over [`OwnedProcessRegistry::subscribe_output`] whenever
/// new stdout or stderr lines are recorded for a child process.
///
/// Use this as a wake signal and then call [`OwnedProcessRegistry::read_output`]
/// to drain the actual [`ProcessOutputLine`] records.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProcessOutputActivity {
    revision: u64,
}

impl ProcessOutputActivity {
    /// Returns the monotonic counter incremented each time a line is recorded
    /// (or dropped when the buffer is full).
    pub fn revision(self) -> u64 {
        self.revision
    }
}

impl ProcessOutputBatch {
    /// Returns `true` if `identity` is currently tracked by this registry.
    pub fn is_known(&self) -> bool {
        self.known
    }

    /// Returns `true` if this child was launched with output capture enabled.
    pub fn is_captured(&self) -> bool {
        self.captured
    }

    /// Returns the captured lines drained by this call.
    pub fn lines(&self) -> &[ProcessOutputLine] {
        &self.lines
    }

    /// Returns the cumulative count of lines dropped because the 10,000-line
    /// or 4 MiB transcript limit was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Returns `true` if more captured lines remain buffered and ready for
    /// another [`OwnedProcessRegistry::read_output`] call.
    pub fn has_more(&self) -> bool {
        self.more
    }
}

/// Status returned by [`OwnedProcessRegistry::poll`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessWait {
    /// The supplied [`ProcessIdentity`] is not owned by this registry (or was
    /// already reaped and fully drained).
    Unknown,
    /// The child process is still running.
    Running,
    /// The child exited, its process group was verified stopped, and it was
    /// reaped.
    Exited {
        /// Exit code returned by the child, if it exited normally.
        code: Option<i32>,
        /// Signal number that terminated the child, if killed by a signal.
        signal: Option<i32>,
    },
}

/// Outcome of [`OwnedProcessRegistry::signal`] or
/// [`OwnedProcessRegistry::signal_root`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessSignalOutcome {
    /// Nothing was signaled: the process had exited, or was no longer this
    /// program's child.
    Gone,
    /// The OS accepted the signal delivery.
    Signaled,
}

/// Result of the first cleanup recovery round run by the retention worker.
#[derive(Debug)]
pub(crate) struct RetainedCleanup {
    completed: oneshot::Receiver<Result<(), ProcessRegistryError>>,
}

impl RetainedCleanup {
    fn pending() -> (
        oneshot::Sender<Result<(), ProcessRegistryError>>,
        RetainedCleanup,
    ) {
        let (completed, receiver) = oneshot::channel();

        (
            completed,
            Self {
                completed: receiver,
            },
        )
    }

    pub(crate) fn finished() -> Self {
        let (completed, receiver) = Self::pending();
        let _ = completed.send(Ok(()));

        receiver
    }
}

impl Future for RetainedCleanup {
    type Output = Result<(), ProcessRegistryError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.completed)
            .poll(context)
            .map(|result| result.expect("the retirement worker answers for every registry"))
    }
}

/// Error returned by [`OwnedProcessRegistry`] operations.
#[derive(Debug)]
#[non_exhaustive]
pub enum ProcessRegistryError {
    /// Reading or revalidating a [`ProcessIdentity`] failed.
    Identity(ProcessIdentityError),
    /// The supplied [`ProcessIdentity`] is neither the current process nor a
    /// child launched by this registry.
    NotOwned(ProcessIdentity),
    /// Starting the program, or preparing to supervise it, failed.
    Spawn {
        /// Executable path or name passed to [`ProcessLaunchSpec::new`].
        program: OsString,
        /// Underlying OS spawn error.
        source: io::Error,
    },
    /// Setting up nonblocking stdout/stderr pipes or spawning output reader
    /// threads failed.
    Capture {
        /// Program whose output could not be captured.
        program: OsString,
        /// Underlying OS error.
        source: io::Error,
    },
    /// Checking or reaping a child's exit status failed.
    Wait {
        /// Program whose status could not be read.
        program: OsString,
        /// PID of the child whose status could not be read.
        pid: u32,
        /// Underlying OS wait error.
        source: io::Error,
    },
    /// Signaling a specific PID failed after verifying its identity.
    ExactSignal(ProcessSignalError),
    /// Signaling an owned child's Unix process group failed.
    GroupSignal {
        /// Program that leads the group.
        program: OsString,
        /// Exact identity of the process-group leader.
        identity: ProcessIdentity,
        /// Underlying OS `kill(2)` error.
        source: io::Error,
    },
    /// Verifying that all processes in an owned child's process group exited
    /// failed or timed out.
    Cleanup {
        /// Program that leads the group.
        program: OsString,
        /// PID of the process-group leader.
        pid: u32,
        /// What kept the cleanup from finishing.
        source: io::Error,
    },
    /// An internal registry mutex was poisoned by a panic on another thread.
    Poisoned(&'static str),
}

impl fmt::Display for ProcessRegistryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Identity(error) => error.fmt(formatter),
            Self::NotOwned(identity) => write!(formatter, "process {identity} is not host-owned"),
            Self::Spawn { program, source } => {
                write!(
                    formatter,
                    "could not start {}: {source}",
                    program.to_string_lossy()
                )
            }
            Self::Capture { program, source } => write!(
                formatter,
                "could not capture the output of {}: {source}",
                program.to_string_lossy()
            ),
            Self::Wait {
                program,
                pid,
                source,
            } => write!(
                formatter,
                "could not wait for {} (process {pid}): {source}",
                program.to_string_lossy()
            ),
            Self::ExactSignal(error) => error.fmt(formatter),
            Self::GroupSignal {
                program,
                identity,
                source,
            } => write!(
                formatter,
                "could not signal {} (process {}): {source}",
                program.to_string_lossy(),
                identity.pid()
            ),
            Self::Cleanup {
                program,
                pid,
                source,
            } => write!(
                formatter,
                "could not end every process of {} (process {pid}): {source}",
                program.to_string_lossy()
            ),
            Self::Poisoned(name) => write!(formatter, "the {name} lock was poisoned"),
        }
    }
}

impl std::error::Error for ProcessRegistryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Identity(error) => error.source(),
            Self::Spawn { source, .. }
            | Self::Capture { source, .. }
            | Self::Wait { source, .. }
            | Self::GroupSignal { source, .. }
            | Self::Cleanup { source, .. } => source.source(),
            Self::ExactSignal(error) => error.source(),
            _ => None,
        }
    }
}

impl From<ProcessIdentityError> for ProcessRegistryError {
    fn from(error: ProcessIdentityError) -> Self {
        Self::Identity(error)
    }
}

/// Launches and tracks child processes owned by the host, with bounded output
/// capture, reuse-safe signaling, resource sampling, and verified process-group
/// cleanup.
///
/// Every child launched through `OwnedProcessRegistry`:
///
/// - starts in its own Unix session (`setsid`) with default signal handlers
///   restored and unrelated parent file descriptors closed on `exec`;
/// - is tracked by its exact [`ProcessIdentity`] rather than a bare PID;
/// - optionally streams stdout and stderr into a bounded in-memory transcript
///   (up to 10,000 lines / 4 MiB) readable via [`Self::read_output`];
/// - loses its entire process group when it is reaped or when the registry is
///   dropped. `Drop` sends `SIGKILL` and returns; a background thread reaps.
///
/// # When this program ends
///
/// Returning from `main`, a panic and [`std::process::exit`] kill every group
/// this program launched. A signal without a handler, `SIGKILL`, an abort and
/// `_exit` end the program before it can run any code:
///
/// - **Linux** then kills each launched child, but not the processes that child
///   started. A child is exempt once it changes its user or gains capabilities,
///   as set-user-ID programs and ones with file capabilities do.
/// - **macOS** has no such mechanism: every launched group keeps running. Handle
///   `SIGINT`, `SIGTERM` and `SIGHUP`, and drop the registry before returning.
///
/// `exec` replaces this program without ending it. macOS keeps every group.
/// Linux kills each launched child at once, or when the new program ends if the
/// main thread launched that child.
///
/// A process that has left its group, with `setsid` for example, outlives this
/// program however it ends.
///
/// # Limits
///
/// - **Linux:** a child launched from any thread but the main one keeps one more
///   thread of this program running until that child exits. A PHP worker starts
///   only in a program with a single thread, so launch from the main thread
///   before that.
/// - **macOS** does not tell when a set-user-ID program such as `/bin/ps`
///   started, so launching one ends it and returns
///   [`ProcessRegistryError::Spawn`]: "could not start /bin/ps: could not
///   inspect process: Operation not permitted".
///
/// # Example
///
/// ```rust,no_run
/// use ripht_host::process::{OwnedProcessRegistry, ProcessLaunchSpec, ProcessWait};
///
/// # fn example() -> Result<(), ripht_host::process::ProcessRegistryError> {
/// let registry = OwnedProcessRegistry::default();
/// let launched = registry.launch(
///     ProcessLaunchSpec::new("/bin/echo")
///         .arguments(["ready"])
///         .capture_output(true),
/// )?;
///
/// loop {
///     if let ProcessWait::Exited { code, .. } = registry.poll(launched.identity())? {
///         println!("exited with {code:?}");
///         break;
///     }
///     std::thread::sleep(std::time::Duration::from_millis(10));
/// }
///
/// let batch = registry.read_output(launched.identity(), 100)?;
/// for line in batch.lines() {
///     println!("{:?}: {}", line.stream(), String::from_utf8_lossy(line.bytes()));
/// }
/// # Ok(())
/// # }
/// ```
pub struct OwnedProcessRegistry {
    children: Mutex<HashMap<ProcessIdentity, Launched>>,
    sampler: Mutex<ProcessSampler>,
    retention: retention::Owner,
}

impl Default for OwnedProcessRegistry {
    fn default() -> Self {
        Self {
            children: Mutex::new(HashMap::new()),
            sampler: Mutex::new(ProcessSampler::default()),
            retention: retention::Owner::default(),
        }
    }
}

impl OwnedProcessRegistry {
    /// Spawns a child process from `specification`, starts it in its own Unix
    /// session (`setsid`), resets inherited signal masks/handlers, closes
    /// unrelated file descriptors on `exec`, and optionally starts stdout/stderr
    /// capture.
    ///
    /// If reading the child's identity or starting output capture fails after
    /// `spawn()`, the partially started child and its process group are cleaned
    /// up before returning an error.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessRegistryError`] if spawning, identity inspection,
    /// output capture, or cleanup fails.
    pub fn launch(
        &self,
        specification: ProcessLaunchSpec,
    ) -> Result<ProcessLaunch, ProcessRegistryError> {
        self.start(specification).map_err(FailedLaunch::roll_back)
    }

    /// Launches without waiting for any process, also when it fails.
    pub(crate) fn start(
        &self,
        specification: ProcessLaunchSpec,
    ) -> Result<ProcessLaunch, FailedLaunch> {
        let mut command = Command::new(&specification.program);
        let destination = if specification.capture_output {
            Stdio::piped
        } else {
            Stdio::inherit
        };
        command
            .args(&specification.arguments)
            .envs(&specification.environment)
            .stdin(Stdio::null())
            .stdout(destination())
            .stderr(destination());
        if let Some(directory) = &specification.directory {
            command.current_dir(directory);
        }

        let leader = Leader::spawn(command).map_err(|source| ProcessRegistryError::Spawn {
            program: specification.program.clone(),
            source,
        })?;
        let identity = leader.identity();
        let mut pending =
            PendingChild::new(retention::OwnedChild::new(leader, self.retention.clone()));
        let capture = if specification.capture_output {
            match Capture::start(pending.child()) {
                Ok(capture) => Some(capture),
                Err(error) => {
                    let CaptureStartError { source, capture } = error;

                    pending.capture = capture;

                    return Err(FailedLaunch {
                        started: Some(Box::new(pending)),
                        error: ProcessRegistryError::Capture {
                            program: specification.program,
                            source,
                        },
                    });
                }
            }
        } else {
            None
        };
        let launched = Launched {
            child: pending.take(),
            identity,
            capture,
            retirement: None,
            #[cfg(test)]
            retained_cleanup_blocked: None,
        };

        self.insert(launched)?;

        Ok(ProcessLaunch { identity })
    }

    fn insert(&self, launched: Launched) -> Result<(), ProcessRegistryError> {
        self.insert_until(launched, cleanup::deadline())
    }

    fn insert_until(
        &self,
        mut launched: Launched,
        deadline: Instant,
    ) -> Result<(), ProcessRegistryError> {
        match self.children.lock() {
            Ok(mut children) => {
                children.insert(launched.identity, launched);

                Ok(())
            }
            Err(poisoned) => {
                let result = launched.retire(deadline);

                // Even refused publication retains exact custody. Cleanup
                // failure must remain visible to the later launch rollback.
                poisoned.into_inner().insert(launched.identity, launched);
                result?;

                Err(ProcessRegistryError::Poisoned("child registry"))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn pause_retention(
        &mut self,
    ) -> (std::sync::mpsc::Sender<()>, Arc<thread::JoinHandle<()>>) {
        let (owner, release, _) = retention::Owner::paused().unwrap();
        let completed = owner.completion();

        self.retention = owner;

        (release, completed)
    }

    /// Kills every owned group before the retirement worker takes them over, so
    /// a program that ends now leaves none of them running.
    pub(crate) fn retain_cleanup(
        mut self,
        completed: impl FnOnce() + Send + 'static,
    ) -> RetainedCleanup {
        let children = self
            .children
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());

        for launched in children.values() {
            let _ = launched.child.signal(Recipient::Group, ProcessSignal::Kill);
        }

        let is_finished = children
            .values()
            .all(|launched| matches!(launched.retirement, Some(Ok(()))));

        // A worker may still have the child of a launch that failed.
        if is_finished && !self.retention.has_worker() {
            completed();

            return RetainedCleanup::finished();
        }

        let (result, cleanup) = RetainedCleanup::pending();
        let owner = self.retention.clone();

        owner.registry(self, Box::new(completed), result);

        cleanup
    }

    /// Measures memory, CPU, and process count for `identity` and all of its
    /// descendants, verifying that `identity` belongs to this host or one of
    /// its registered children.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessRegistryError::NotOwned`] if `identity` is not owned by
    /// this registry, or an identity/lock error.
    pub fn sample(
        &self,
        identity: ProcessIdentity,
    ) -> Result<Option<ProcessSample>, ProcessRegistryError> {
        self.authorize(identity)?;
        self.sampler
            .lock()
            .map_err(|_| ProcessRegistryError::Poisoned("process sampler"))?
            .sample_tree(identity)
            .map_err(Into::into)
    }

    /// Delivers `signal` to `identity` after verifying ownership and start
    /// token.
    ///
    /// For registered children, the signal is sent to the child's entire Unix
    /// process group (`kill(-pid, sig)`) so grandchildren receive it too, also
    /// after the child itself has exited and until [`Self::poll`] reaps it. For
    /// the current host process itself, only that single PID is signaled.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessRegistryError::NotOwned`] if `identity` is not owned by
    /// this registry, or a signal/identity error.
    pub fn signal(
        &self,
        identity: ProcessIdentity,
        signal: ProcessSignal,
    ) -> Result<ProcessSignalOutcome, ProcessRegistryError> {
        self.deliver(identity, Recipient::Group, signal)
    }

    /// Delivers `signal` to the root process of `identity` only (never to its
    /// process group).
    ///
    /// Use this when sending a wake/drain doorbell such as
    /// [`ProcessSignal::Urgent`] to a service supervisor without hitting its
    /// worker children. Use [`Self::signal`] for process-tree teardown.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessRegistryError::NotOwned`] if `identity` is not owned by
    /// this registry, or a signal/identity error.
    pub fn signal_root(
        &self,
        identity: ProcessIdentity,
        signal: ProcessSignal,
    ) -> Result<ProcessSignalOutcome, ProcessRegistryError> {
        self.deliver(identity, Recipient::Leader, signal)
    }

    fn deliver(
        &self,
        identity: ProcessIdentity,
        recipient: Recipient,
        signal: ProcessSignal,
    ) -> Result<ProcessSignalOutcome, ProcessRegistryError> {
        if identity.pid().get() == std::process::id() {
            if !identity.is_current()? {
                return Ok(ProcessSignalOutcome::Gone);
            }

            signal_exact(identity, signal).map_err(ProcessRegistryError::ExactSignal)?;

            return Ok(ProcessSignalOutcome::Signaled);
        }

        // The lock keeps another caller from reaping the child in between.
        let children = self
            .children
            .lock()
            .map_err(|_| ProcessRegistryError::Poisoned("child registry"))?;

        let child = &children
            .get(&identity)
            .ok_or(ProcessRegistryError::NotOwned(identity))?
            .child;

        child
            .signal(recipient, signal)
            .map_err(|source| ProcessRegistryError::GroupSignal {
                program: child.program(),
                identity,
                source,
            })
    }

    /// Drains up to `max` buffered stdout/stderr lines captured for `identity`.
    ///
    /// Once a child has exited and its last buffered line has been drained, its
    /// entry is removed from the registry.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessRegistryError::Poisoned`] if the registry or transcript
    /// lock was poisoned.
    pub fn read_output(
        &self,
        identity: ProcessIdentity,
        max: usize,
    ) -> Result<ProcessOutputBatch, ProcessRegistryError> {
        let mut children = self
            .children
            .lock()
            .map_err(|_| ProcessRegistryError::Poisoned("child registry"))?;
        let Some(launched) = children.get(&identity) else {
            return Ok(ProcessOutputBatch {
                known: false,
                captured: false,
                lines: Vec::new(),
                dropped: 0,
                more: false,
            });
        };
        let Some(capture) = &launched.capture else {
            return Ok(ProcessOutputBatch {
                known: true,
                captured: false,
                lines: Vec::new(),
                dropped: 0,
                more: false,
            });
        };
        let (lines, dropped, more) = capture.drain(max)?;
        if launched.exit().is_some() && !more {
            children.remove(&identity);
        }

        Ok(ProcessOutputBatch {
            known: true,
            captured: true,
            lines,
            dropped,
            more,
        })
    }

    /// Returns a [`watch::Receiver`] notified whenever new stdout/stderr lines
    /// are recorded for `identity`, or `Ok(None)` if `identity` is unknown or
    /// was launched without output capture.
    ///
    /// The watch starts at the latest revision; call [`Self::read_output`]
    /// after subscribing to drain any lines captured beforehand.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessRegistryError::Poisoned`] if the registry lock was
    /// poisoned.
    pub fn subscribe_output(
        &self,
        identity: ProcessIdentity,
    ) -> Result<Option<watch::Receiver<ProcessOutputActivity>>, ProcessRegistryError> {
        let children = self
            .children
            .lock()
            .map_err(|_| ProcessRegistryError::Poisoned("child registry"))?;

        Ok(children
            .get(&identity)
            .and_then(|launched| launched.capture.as_ref())
            .map(Capture::subscribe))
    }

    /// Checks whether `identity` has exited; once it exits, verifies its
    /// entire Unix process group has stopped, stops output readers, and reaps
    /// the child.
    ///
    /// Returns [`ProcessWait::Running`] immediately while the child is alive.
    /// When the child has exited, process-group verification may block briefly
    /// (up to the 2-second cleanup timeout) before returning
    /// [`ProcessWait::Exited`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessRegistryError::Wait`] or [`ProcessRegistryError::Cleanup`]
    /// if checking status or retiring the child's process group fails.
    pub fn poll(&self, identity: ProcessIdentity) -> Result<ProcessWait, ProcessRegistryError> {
        let mut children = self
            .children
            .lock()
            .map_err(|_| ProcessRegistryError::Poisoned("child registry"))?;
        let Some(launched) = children.get_mut(&identity) else {
            return Ok(ProcessWait::Unknown);
        };

        if let Some(result) = &launched.retirement {
            launched.retirement_result(result)?;

            return Ok(launched
                .exit()
                .expect("verified retirement collected the child"));
        }
        if !launched
            .child
            .has_exited()
            .map_err(|source| ProcessRegistryError::Wait {
                program: launched.child.program(),
                pid: identity.pid().get(),
                source,
            })?
        {
            return Ok(ProcessWait::Running);
        }

        launched.retire(cleanup::deadline())?;

        let exit = launched
            .exit()
            .expect("retirement collected the direct child");

        if launched.capture.is_none() {
            children.remove(&identity);
        }

        Ok(exit)
    }

    /// Whether [`Self::poll`] would answer [`ProcessWait::Running`]. Never waits
    /// for a process.
    pub(crate) fn is_running(&self, identity: ProcessIdentity) -> bool {
        self.children.lock().is_ok_and(|children| {
            children.get(&identity).is_some_and(|launched| {
                launched.retirement.is_none() && matches!(launched.child.has_exited(), Ok(false))
            })
        })
    }

    pub(crate) fn cleanup(&mut self) -> Result<(), ProcessRegistryError> {
        let deadline = cleanup::deadline();
        let children = self
            .children
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        let mut first = None;

        for launched in children.values_mut() {
            if let Err(error) = launched.retire(deadline) {
                first.get_or_insert(error);
            }
        }

        first.map_or(Ok(()), Err)
    }

    #[cfg(test)]
    pub(crate) fn inject_cleanup_failure(&self, identity: ProcessIdentity) {
        let mut children = self.children.lock().unwrap();
        let child = children.get_mut(&identity).unwrap();

        let _ = child.retire_with(cleanup::deadline(), |_, _| {
            Err(io::Error::other("injected owned cleanup failure"))
        });
    }

    #[cfg(test)]
    pub(crate) fn block_retained_cleanup(
        &self,
        identity: ProcessIdentity,
    ) -> Arc<std::sync::atomic::AtomicBool> {
        let blocked = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut children = self.children.lock().unwrap();
        let child = children.get_mut(&identity).unwrap();

        child.retained_cleanup_blocked = Some(blocked.clone());

        blocked
    }

    fn authorize(&self, identity: ProcessIdentity) -> Result<(), ProcessRegistryError> {
        if identity.pid().get() == std::process::id() {
            return Ok(());
        }
        let children = self
            .children
            .lock()
            .map_err(|_| ProcessRegistryError::Poisoned("child registry"))?;
        if children.contains_key(&identity) {
            Ok(())
        } else {
            Err(ProcessRegistryError::NotOwned(identity))
        }
    }
}

// The spawn result has cleanup ownership before identity and capture setup can
// fail or unwind. Taking the Child transfers that responsibility exactly once.
struct PendingChild {
    child: Option<retention::OwnedChild>,
    capture: Option<Capture>,
}

impl PendingChild {
    fn new(child: retention::OwnedChild) -> Self {
        Self {
            child: Some(child),
            capture: None,
        }
    }

    fn child(&mut self) -> &mut Leader {
        self.child
            .as_mut()
            .expect("pending child has not transferred")
    }

    fn take(&mut self) -> retention::OwnedChild {
        self.child
            .take()
            .expect("pending child has not transferred")
    }

    fn retire(&mut self) -> Result<(), ProcessRegistryError> {
        let deadline = cleanup::deadline();
        let ended = self.child().retire(deadline, cleanup::retire_group);
        let captured = self
            .capture
            .as_mut()
            .map_or(Ok(()), |capture| capture.finish(deadline));

        ended
            .and(captured)
            .map_err(|source| self.child().cleanup_error(source))
    }
}

/// A launch that failed, with what it had started.
pub(crate) struct FailedLaunch {
    started: Option<Box<PendingChild>>,
    error: ProcessRegistryError,
}

impl FailedLaunch {
    /// Ends what the launch started, which may wait for processes to end, and
    /// returns why the launch failed or why the rollback did.
    pub(crate) fn roll_back(self) -> ProcessRegistryError {
        self.started
            .and_then(|mut started| started.retire().err())
            .unwrap_or(self.error)
    }
}

impl From<ProcessRegistryError> for FailedLaunch {
    fn from(error: ProcessRegistryError) -> Self {
        Self {
            started: None,
            error,
        }
    }
}

impl Drop for PendingChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            child.transfer(self.capture.take());
        }
    }
}

struct Launched {
    child: retention::OwnedChild,
    identity: ProcessIdentity,
    capture: Option<Capture>,
    retirement: Option<Result<(), Arc<io::Error>>>,
    #[cfg(test)]
    retained_cleanup_blocked: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl Launched {
    fn exit(&self) -> Option<ProcessWait> {
        self.child.exit_status().map(|status| ProcessWait::Exited {
            code: status.code(),
            signal: status.signal(),
        })
    }

    fn finish_retained(&mut self) -> Result<(), ProcessRegistryError> {
        #[cfg(test)]
        if self
            .retained_cleanup_blocked
            .as_ref()
            .is_some_and(|blocked| blocked.load(std::sync::atomic::Ordering::Acquire))
        {
            return Err(self.child.cleanup_error(io::Error::other("held by a test")));
        }

        retention::finish_owned(&mut self.child, self.capture.as_mut())
            .map_err(|source| self.child.cleanup_error(source))
    }

    fn retire(&mut self, deadline: Instant) -> Result<(), ProcessRegistryError> {
        self.retire_with(deadline, cleanup::retire_group)
    }

    fn retire_with(
        &mut self,
        deadline: Instant,
        verify: impl FnOnce(u32, Instant) -> io::Result<()>,
    ) -> Result<(), ProcessRegistryError> {
        if let Some(result) = &self.retirement {
            return self.retirement_result(result);
        }

        // Publish failure before any effect so unwinding cannot acknowledge an
        // incomplete attempt.
        self.retirement = Some(Err(Arc::new(io::Error::other(
            "owned retirement was interrupted",
        ))));

        let ended = self.child.retire(deadline, verify);
        let captured = self
            .capture
            .as_mut()
            .map_or(Ok(()), |capture| capture.finish(deadline));
        let result = ended.and(captured).map_err(Arc::new);
        let returned = self.retirement_result(&result);

        self.retirement = Some(result);

        returned
    }

    fn retirement_result(
        &self,
        result: &Result<(), Arc<io::Error>>,
    ) -> Result<(), ProcessRegistryError> {
        match result {
            Ok(()) => Ok(()),
            Err(error) => Err(self
                .child
                .cleanup_error(io::Error::new(error.kind(), error.clone()))),
        }
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        self.child.transfer(self.capture.take());
    }
}

struct Capture {
    transcript: Arc<Mutex<Transcript>>,
    activity: watch::Sender<ProcessOutputActivity>,
    readers: Vec<thread::JoinHandle<io::Result<()>>>,
    cancel: child_output::CancelSignal,
}

struct CaptureStartError {
    source: io::Error,
    capture: Option<Capture>,
}

impl CaptureStartError {
    fn before_capture(source: io::Error) -> Self {
        Self {
            source,
            capture: None,
        }
    }
}

impl Capture {
    fn start(child: &mut Leader) -> Result<Self, CaptureStartError> {
        let (stdout, stderr) = child
            .take_output()
            .map_err(CaptureStartError::before_capture)?;

        child_output::set_nonblocking(&stdout).map_err(CaptureStartError::before_capture)?;
        child_output::set_nonblocking(&stderr).map_err(CaptureStartError::before_capture)?;

        let transcript = Arc::new(Mutex::new(Transcript::default()));
        let (activity, _) = watch::channel(ProcessOutputActivity::default());
        let cancel =
            child_output::CancelSignal::open().map_err(CaptureStartError::before_capture)?;
        let stdout_cancel = cancel.watch().map_err(CaptureStartError::before_capture)?;
        let stderr_cancel = cancel.watch().map_err(CaptureStartError::before_capture)?;
        let launched = Instant::now();
        let capture = Self {
            transcript,
            activity,
            readers: Vec::with_capacity(2),
            cancel,
        };

        let reader = spawn_reader(
            stdout,
            ProcessOutputStream::Stdout,
            &capture.transcript,
            capture.activity.clone(),
            launched,
            stdout_cancel,
        );
        let capture = capture.with_reader(reader)?;
        let reader = spawn_reader(
            stderr,
            ProcessOutputStream::Stderr,
            &capture.transcript,
            capture.activity.clone(),
            launched,
            stderr_cancel,
        );

        capture.with_reader(reader)
    }

    fn with_reader(
        mut self,
        reader: io::Result<thread::JoinHandle<io::Result<()>>>,
    ) -> Result<Self, CaptureStartError> {
        match reader {
            Ok(reader) => {
                self.readers.push(reader);

                Ok(self)
            }
            Err(source) => Err(CaptureStartError {
                source,
                capture: Some(self),
            }),
        }
    }

    fn subscribe(&self) -> watch::Receiver<ProcessOutputActivity> {
        self.activity.subscribe()
    }

    fn drain(
        &self,
        max: usize,
    ) -> Result<(Vec<ProcessOutputLine>, u64, bool), ProcessRegistryError> {
        let mut transcript = self
            .transcript
            .lock()
            .map_err(|_| ProcessRegistryError::Poisoned("process transcript"))?;
        let lines = transcript.drain(max);
        let dropped = transcript.dropped;
        let more = !transcript.lines.is_empty();

        Ok((lines, dropped, more))
    }

    fn finish(&mut self, deadline: Instant) -> io::Result<()> {
        if self.readers.is_empty() {
            return Ok(());
        }

        let drain = deadline.min(Instant::now() + CAPTURE_DRAIN_TIMEOUT);
        let mut failure = None;

        if child_output::wait_for_threads(&self.readers, drain)
            != child_output::ThreadWait::Finished
        {
            failure = self.cancel.signal().err();

            let cancel = deadline.min(Instant::now() + CAPTURE_CANCEL_TIMEOUT);

            child_output::wait_for_threads(&self.readers, cancel);
        }

        let mut unfinished = Vec::new();

        for reader in self.readers.drain(..) {
            if !reader.is_finished() {
                failure.get_or_insert_with(|| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "owned output reader did not finish before the cleanup deadline",
                    )
                });

                unfinished.push(reader);

                continue;
            }

            match reader.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    failure.get_or_insert(error);
                }
                Err(payload) => {
                    drop(payload);

                    failure.get_or_insert_with(|| io::Error::other("owned output reader panicked"));
                }
            }
        }

        self.readers = unfinished;

        failure.map_or(Ok(()), Err)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.cancel.signal();
    }
}

#[derive(Default)]
struct Transcript {
    lines: VecDeque<ProcessOutputLine>,
    dropped: u64,
    bytes: usize,
    revision: u64,
}

impl Transcript {
    fn push(
        &mut self,
        stream: ProcessOutputStream,
        elapsed: Duration,
        bytes: Vec<u8>,
        terminator: ProcessOutputTerminator,
    ) -> ProcessOutputActivity {
        self.revision = self.revision.saturating_add(1);
        if self.lines.len() >= MAX_TRANSCRIPT_LINES
            || self.bytes.saturating_add(bytes.len()) > MAX_TRANSCRIPT_BYTES
        {
            self.dropped = self.dropped.saturating_add(1);
            return ProcessOutputActivity {
                revision: self.revision,
            };
        }
        self.bytes += bytes.len();
        self.lines.push_back(ProcessOutputLine {
            sequence: self.revision,
            stream,
            elapsed,
            bytes,
            terminator,
        });

        ProcessOutputActivity {
            revision: self.revision,
        }
    }

    fn drain(&mut self, max: usize) -> Vec<ProcessOutputLine> {
        let taken = max.min(self.lines.len());
        let lines: Vec<_> = self.lines.drain(..taken).collect();
        self.bytes -= lines.iter().map(|line| line.bytes.len()).sum::<usize>();
        lines
    }
}

fn spawn_reader(
    source: impl Read + AsRawFd + Send + 'static,
    stream: ProcessOutputStream,
    transcript: &Arc<Mutex<Transcript>>,
    activity: watch::Sender<ProcessOutputActivity>,
    launched: Instant,
    cancel: child_output::CancelWatch,
) -> io::Result<thread::JoinHandle<io::Result<()>>> {
    #[cfg(test)]
    retirement_tests::fail_injected_reader()?;

    let transcript = Arc::clone(transcript);

    thread::Builder::new()
        .spawn(move || read_lines(source, stream, &transcript, &activity, launched, &cancel))
}

fn read_lines(
    mut source: impl Read + AsRawFd,
    stream: ProcessOutputStream,
    transcript: &Mutex<Transcript>,
    activity: &watch::Sender<ProcessOutputActivity>,
    launched: Instant,
    cancel: &child_output::CancelWatch,
) -> io::Result<()> {
    let mut buffer = [0_u8; 8 * 1024];
    let mut framer = OutputFramer::default();

    loop {
        let read = match source.read(&mut buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                match child_output::wait_for_output(&source, cancel)? {
                    child_output::OutputWait::Readable => continue,
                    child_output::OutputWait::Canceled => break,
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if read == 0 {
            break;
        }

        framer.push(&buffer[..read], |bytes, terminator| {
            record(transcript, activity, stream, launched, bytes, terminator);
        });
    }
    framer.finish(|bytes, terminator| {
        record(transcript, activity, stream, launched, bytes, terminator);
    });

    Ok(())
}

enum FramingState {
    Content(Vec<u8>),
    PendingCr(Vec<u8>),
}

struct OutputFramer {
    state: FramingState,
}

impl Default for OutputFramer {
    fn default() -> Self {
        Self {
            state: FramingState::Content(Vec::new()),
        }
    }
}

impl OutputFramer {
    fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(Vec<u8>, ProcessOutputTerminator)) {
        for &byte in bytes {
            if matches!(self.state, FramingState::PendingCr(_)) {
                let content = self.take_content();
                if byte == b'\n' {
                    emit(content, ProcessOutputTerminator::CrLf);
                    continue;
                }
                emit(content, ProcessOutputTerminator::Cr);
            }

            match &mut self.state {
                FramingState::Content(content) => match byte {
                    b'\n' => emit(std::mem::take(content), ProcessOutputTerminator::Lf),
                    b'\r' => {
                        let content = std::mem::take(content);
                        self.state = FramingState::PendingCr(content);
                    }
                    _ => {
                        content.push(byte);
                        if content.len() == MAX_LINE_BYTES {
                            emit(std::mem::take(content), ProcessOutputTerminator::Chunk);
                        }
                    }
                },
                FramingState::PendingCr(_) => unreachable!("pending CR was resolved above"),
            }
        }
    }

    fn finish(&mut self, mut emit: impl FnMut(Vec<u8>, ProcessOutputTerminator)) {
        match std::mem::replace(&mut self.state, FramingState::Content(Vec::new())) {
            FramingState::Content(content) if content.is_empty() => {}
            FramingState::Content(content) => emit(content, ProcessOutputTerminator::None),
            FramingState::PendingCr(content) => emit(content, ProcessOutputTerminator::Cr),
        }
    }

    fn take_content(&mut self) -> Vec<u8> {
        match std::mem::replace(&mut self.state, FramingState::Content(Vec::new())) {
            FramingState::Content(content) | FramingState::PendingCr(content) => content,
        }
    }
}

fn record(
    transcript: &Mutex<Transcript>,
    activity: &watch::Sender<ProcessOutputActivity>,
    stream: ProcessOutputStream,
    launched: Instant,
    bytes: Vec<u8>,
    terminator: ProcessOutputTerminator,
) {
    if let Ok(mut transcript) = transcript.lock() {
        let next = transcript.push(stream, launched.elapsed(), bytes, terminator);
        drop(transcript);
        activity.send_replace(next);
    }
}

mod cleanup;
mod leader;
mod retention;

#[cfg(test)]
mod retirement_tests;

#[cfg(test)]
mod tests {
    use super::retirement_tests::LIMIT;
    use super::*;

    #[test]
    fn launch_environment_bulk_addition_preserves_overlay_and_hides_values() {
        let secret = "launch-debug-secret";
        let specification = ProcessLaunchSpec::new("/bin/true")
            .environment("FIRST", "one")
            .environments([("SECOND", "two"), ("SECRET", secret)]);

        assert_eq!(specification.environment.len(), 3);
        assert_eq!(
            specification.environment.get(std::ffi::OsStr::new("FIRST")),
            Some(&OsString::from("one"))
        );
        assert!(!format!("{specification:?}").contains(secret));
    }

    #[test]
    fn a_launched_service_inherits_only_its_stdio() {
        let (peer, stray) = crate::process::inheritance::test_support::stray_descriptor();
        let registry = OwnedProcessRegistry::default();
        let launched = registry
            .launch(ProcessLaunchSpec::new("/bin/sleep").arguments(["5"]))
            .expect("launch service fixture");
        drop(stray);

        let released = std::panic::catch_unwind(|| {
            crate::process::inheritance::test_support::assert_stray_released(peer);
        });
        registry
            .signal(launched.identity(), ProcessSignal::Kill)
            .expect("stop service fixture");
        if let Err(panic) = released {
            std::panic::resume_unwind(panic);
        }
    }

    fn wait_for_exit(registry: &OwnedProcessRegistry, identity: ProcessIdentity) -> ProcessWait {
        let deadline = Instant::now() + LIMIT;
        loop {
            let state = registry.poll(identity).expect("poll child");
            if !matches!(state, ProcessWait::Running) {
                return state;
            }
            assert!(Instant::now() < deadline, "child {identity} did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn captured(script: &str) -> Vec<ProcessOutputLine> {
        let registry = OwnedProcessRegistry::default();
        let launched = registry
            .launch(
                ProcessLaunchSpec::new("/bin/sh")
                    .arguments(["-c", script])
                    .capture_output(true),
            )
            .expect("launch capture fixture");
        let identity = launched.identity();
        assert!(matches!(
            wait_for_exit(&registry, identity),
            ProcessWait::Exited { .. }
        ));

        registry
            .read_output(identity, usize::MAX)
            .expect("drain capture fixture")
            .lines
    }

    fn framed(chunks: &[&[u8]]) -> Vec<(Vec<u8>, ProcessOutputTerminator)> {
        let mut records = Vec::new();
        let mut framer = OutputFramer::default();
        for chunk in chunks {
            framer.push(chunk, |bytes, terminator| {
                records.push((bytes, terminator));
            });
        }
        framer.finish(|bytes, terminator| records.push((bytes, terminator)));

        records
    }

    #[test]
    fn observer_and_census_failures_retain_the_unreaped_session_leader() {
        for cause in ["observer allocation failed", "group census failed"] {
            let registry = OwnedProcessRegistry::default();
            let launch = registry
                .launch(ProcessLaunchSpec::new("sleep").arguments(["30"]))
                .unwrap();
            let identity = launch.identity();
            let completed = registry.retention.completion();
            let mut children = registry.children.lock().unwrap();
            let child = children.get_mut(&identity).unwrap();
            let first = child
                .retire_with(cleanup::deadline(), |_, _| Err(io::Error::other(cause)))
                .unwrap_err();
            let repeated = child.retire(cleanup::deadline()).unwrap_err();

            assert!(first.to_string().contains(cause));

            assert_eq!(first.to_string(), repeated.to_string());

            assert!(child.exit().is_none());

            // SAFETY: the unreaped fixture Child still reserves this PID.
            assert_eq!(
                unsafe { libc::kill(identity.pid().get() as libc::pid_t, 0) },
                0
            );

            drop(children);

            drop(registry);

            retirement_tests::finish_worker(completed);
        }
    }

    #[test]
    fn partial_launch_verification_failure_retains_retry_authority() {
        let registry = OwnedProcessRegistry::default();
        let launch = registry
            .launch(ProcessLaunchSpec::new("sleep").arguments(["30"]))
            .unwrap();
        let identity = launch.identity();
        let completed = registry.retention.completion();
        let mut owned = registry.children.lock().unwrap().remove(&identity).unwrap();
        let error = owned
            .child
            .retire(cleanup::deadline(), |_, _| {
                Err(io::Error::other("observer unavailable"))
            })
            .unwrap_err();

        assert!(error.to_string().contains("observer unavailable"));

        assert!(owned.exit().is_none());

        // SAFETY: the failed cleanup has not collected this fixture Child.
        assert_eq!(
            unsafe { libc::kill(identity.pid().get() as libc::pid_t, 0) },
            0
        );

        drop(owned);

        drop(registry);

        retirement_tests::finish_worker(completed);
    }

    #[test]
    fn launch_capture_wait_and_drain_are_one_owned_transaction() {
        let registry = OwnedProcessRegistry::default();
        let launched = registry
            .launch(
                ProcessLaunchSpec::new("/bin/sh")
                    .arguments(["-c", "printf 'one\\ntwo\\n'; printf 'bad\\n' >&2"])
                    .capture_output(true),
            )
            .expect("launch fixture");
        let identity = launched.identity();

        assert!(matches!(
            wait_for_exit(&registry, identity),
            ProcessWait::Exited { .. }
        ));
        let output = registry.read_output(identity, 100).expect("drain output");

        assert!(output.is_known());
        assert!(output.is_captured());
        assert_eq!(output.lines().len(), 3);
        assert_eq!(output.dropped(), 0);
        assert!(!output.has_more());
        assert!(
            !registry
                .read_output(identity, 100)
                .expect("final drain")
                .is_known()
        );
    }

    #[test]
    fn stale_identity_cannot_read_wait_or_subscribe_to_retained_child_state() {
        let registry = OwnedProcessRegistry::default();
        let launched = registry
            .launch(
                ProcessLaunchSpec::new("/bin/sh")
                    .arguments(["-c", "printf 'owned\\n'"])
                    .capture_output(true),
            )
            .expect("launch exact-identity fixture");
        let identity = launched.identity();
        let stale = ProcessIdentity::from_start_token(
            identity.pid().get(),
            identity.start_token().wrapping_add(1),
        )
        .expect("stale identity value");

        assert!(
            registry
                .subscribe_output(identity)
                .expect("subscribe exact")
                .is_some()
        );
        assert!(
            registry
                .subscribe_output(stale)
                .expect("subscribe stale")
                .is_none()
        );
        assert!(matches!(
            wait_for_exit(&registry, identity),
            ProcessWait::Exited { .. }
        ));
        assert_eq!(
            registry.poll(stale).expect("poll stale"),
            ProcessWait::Unknown
        );
        assert!(
            !registry
                .read_output(stale, 10)
                .expect("read stale")
                .is_known()
        );

        let retained = registry.read_output(identity, 10).expect("read exact");
        assert!(retained.is_known());
        assert_eq!(retained.lines().len(), 1);
        assert_eq!(retained.lines()[0].bytes(), b"owned");
    }

    #[test]
    fn mismatched_identity_cannot_sample_or_signal() {
        let registry = OwnedProcessRegistry::default();
        let current = ProcessIdentity::current().expect("current identity");
        let stale = ProcessIdentity {
            start_token: current.start_token().wrapping_add(1),
            ..current
        };

        assert!(registry.sample(stale).expect("sample stale").is_none());
        assert_eq!(
            registry
                .signal(stale, ProcessSignal::Terminate)
                .expect("signal stale"),
            ProcessSignalOutcome::Gone
        );
    }

    #[test]
    fn a_stopped_child_runs_until_it_exits() {
        let registry = OwnedProcessRegistry::default();
        let child = registry
            .launch(ProcessLaunchSpec::new("/bin/sh").arguments(["-c", "kill -STOP $$; exit 7"]))
            .expect("launch stopping child")
            .identity();
        let pid = child.pid().get();
        retirement_tests::wait_until_stopped(pid);

        assert_eq!(
            registry.poll(child).expect("poll stopped child"),
            ProcessWait::Running
        );

        // SAFETY: `pid` is this fixture's unreaped child.
        assert_eq!(unsafe { libc::kill(pid.cast_signed(), libc::SIGCONT) }, 0);
        assert!(matches!(
            wait_for_exit(&registry, child),
            ProcessWait::Exited { code: Some(7), .. }
        ));
    }

    #[test]
    fn child_outside_the_registry_has_no_authority() {
        let registry = OwnedProcessRegistry::default();
        let child = retirement_tests::sleeping();
        let owner = retention::Owner::default();
        let mut pending = PendingChild::new(retention::OwnedChild::new(child, owner));
        let identity = ProcessIdentity::read(pending.child().id())
            .expect("read child identity")
            .expect("live child");

        assert!(matches!(
            registry.signal(identity, ProcessSignal::Kill),
            Err(ProcessRegistryError::NotOwned(found)) if found == identity
        ));

        pending.retire().expect("collect exact fixture child");
    }

    #[test]
    fn framing_classifies_lf_cr_and_crlf() {
        assert_eq!(
            framed(&[b"lf\ncr\rcrlf\r\n"]),
            vec![
                (b"lf".to_vec(), ProcessOutputTerminator::Lf),
                (b"cr".to_vec(), ProcessOutputTerminator::Cr),
                (b"crlf".to_vec(), ProcessOutputTerminator::CrLf),
            ]
        );
    }

    #[test]
    fn framing_classifies_crlf_split_across_reads() {
        assert_eq!(
            framed(&[b"split\r", b"\nnext\n"]),
            vec![
                (b"split".to_vec(), ProcessOutputTerminator::CrLf),
                (b"next".to_vec(), ProcessOutputTerminator::Lf),
            ]
        );
    }

    #[test]
    fn framing_preserves_empty_records() {
        assert_eq!(
            framed(&[b"\n\r\r\n"]),
            vec![
                (Vec::new(), ProcessOutputTerminator::Lf),
                (Vec::new(), ProcessOutputTerminator::Cr),
                (Vec::new(), ProcessOutputTerminator::CrLf),
            ]
        );
    }

    #[test]
    fn framing_preserves_eof_without_terminator_and_non_utf8_bytes() {
        assert_eq!(
            framed(&[b"a\xffb"]),
            vec![(b"a\xffb".to_vec(), ProcessOutputTerminator::None,)]
        );
    }

    #[test]
    fn framing_emits_exact_size_chunks_without_an_extra_eof_record() {
        let content = vec![b'x'; MAX_LINE_BYTES];
        let mut records = Vec::new();
        let mut framer = OutputFramer::default();

        framer.push(&content, |bytes, terminator| {
            records.push((bytes, terminator));
        });
        assert_eq!(
            records,
            vec![(content.clone(), ProcessOutputTerminator::Chunk)]
        );

        framer.finish(|bytes, terminator| records.push((bytes, terminator)));
        assert_eq!(records, vec![(content, ProcessOutputTerminator::Chunk)]);
    }

    #[test]
    fn exact_size_chunk_keeps_a_following_terminator_separate() {
        let mut input = vec![b'x'; MAX_LINE_BYTES];
        input.push(b'\n');
        let records = framed(&[&input]);

        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0.len(), MAX_LINE_BYTES);
        assert_eq!(records[0].1, ProcessOutputTerminator::Chunk);
        assert_eq!(records[1], (Vec::new(), ProcessOutputTerminator::Lf));
    }

    #[test]
    fn captured_records_expose_raw_bytes_and_terminators_separately() {
        let lines = captured(r"printf 'unterminated\ra\r\nb\na\377b'");
        let records: Vec<(&[u8], ProcessOutputTerminator)> = lines
            .iter()
            .map(|line| (line.bytes(), line.terminator()))
            .collect();

        assert_eq!(
            records,
            vec![
                (b"unterminated".as_slice(), ProcessOutputTerminator::Cr),
                (b"a".as_slice(), ProcessOutputTerminator::CrLf),
                (b"b".as_slice(), ProcessOutputTerminator::Lf),
                (b"a\xffb".as_slice(), ProcessOutputTerminator::None),
            ]
        );
    }

    #[test]
    fn uncaptured_child_is_reaped_and_removed() {
        let registry = OwnedProcessRegistry::default();
        let launched = registry
            .launch(ProcessLaunchSpec::new("/bin/sh").arguments(["-c", "exit 7"]))
            .expect("launch uncaptured fixture");
        let identity = launched.identity();

        assert_eq!(
            wait_for_exit(&registry, identity),
            ProcessWait::Exited {
                code: Some(7),
                signal: None,
            }
        );
        assert!(
            !registry
                .read_output(identity, 1)
                .expect("read removed child")
                .is_known()
        );
    }

    #[test]
    fn signaling_a_launched_child_reaches_its_descendants() {
        let registry = OwnedProcessRegistry::default();
        let launched = registry
            .launch(
                ProcessLaunchSpec::new("/bin/sh")
                    .arguments([
                        "-c",
                        "trap 'wait; exit 0' TERM; sh -c 'echo $$; exec sleep 30' & wait",
                    ])
                    .capture_output(true),
            )
            .expect("launch process-tree fixture");
        let identity = launched.identity();
        let deadline = Instant::now() + LIMIT;
        let descendant = loop {
            let output = registry
                .read_output(identity, 10)
                .expect("read descendant PID");
            if let Some(line) = output.lines().first() {
                break std::str::from_utf8(line.bytes())
                    .expect("descendant PID text")
                    .parse::<u32>()
                    .expect("descendant PID");
            }
            assert!(Instant::now() < deadline, "descendant PID was not captured");
            thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(
            registry
                .signal(identity, ProcessSignal::Terminate)
                .expect("signal owned tree"),
            ProcessSignalOutcome::Signaled
        );
        assert!(matches!(
            wait_for_exit(&registry, identity),
            ProcessWait::Exited { .. }
        ));
        let deadline = Instant::now() + LIMIT;
        while ProcessIdentity::read(descendant)
            .expect("inspect descendant")
            .is_some()
        {
            assert!(Instant::now() < deadline, "descendant survived owned stop");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn polling_an_exited_root_kills_its_exact_surviving_descendant() {
        let registry = OwnedProcessRegistry::default();
        let launched = registry
            .launch(
                ProcessLaunchSpec::new("/bin/sh")
                    .arguments([
                        "-c",
                        "sh -c 'trap \"\" TERM; printf \"ready\\n\"; exec sleep 30' & printf 'pid:%s\\n' \"$!\"; exit 23",
                    ])
                    .capture_output(true),
            )
            .expect("launch exited-root fixture");
        let root = launched.identity();
        let deadline = Instant::now() + LIMIT;
        let mut descendant_pid = None;
        let mut descendant_ready = false;
        while descendant_pid.is_none() || !descendant_ready {
            let output = registry.read_output(root, 10).expect("read fixture state");
            for line in output.lines() {
                if line.bytes() == b"ready" {
                    descendant_ready = true;
                } else if let Some(pid) = line.bytes().strip_prefix(b"pid:") {
                    descendant_pid = Some(
                        std::str::from_utf8(pid)
                            .expect("descendant PID text")
                            .parse::<u32>()
                            .expect("descendant PID"),
                    );
                }
            }
            assert!(Instant::now() < deadline, "fixture did not become ready");
            thread::sleep(Duration::from_millis(10));
        }
        let descendant = ProcessIdentity::read(descendant_pid.expect("descendant PID captured"))
            .expect("inspect descendant")
            .expect("live descendant");

        let (_sender, receiver) = super::super::events::wake_channel().unwrap();
        let mut observer = super::super::events::ProcessEventWait::observer(receiver).unwrap();
        let watch = observer.watch(descendant).unwrap();

        signal_exact(descendant, ProcessSignal::Terminate).expect("send ignored TERM");
        thread::sleep(Duration::from_millis(50));
        assert!(
            descendant.is_current().expect("reinspect descendant"),
            "fixture descendant did not resist TERM"
        );
        assert_eq!(
            wait_for_exit(&registry, root),
            ProcessWait::Exited {
                code: Some(23),
                signal: None,
            }
        );

        let events = observer.wait_until(Some(Instant::now())).unwrap();

        assert!(
            events
                .as_slice()
                .contains(&super::super::events::ProcessEvent::ProcessExited {
                    watch,
                    process: descendant,
                }),
            "registry completion must already include the exact descendant's kernel exit"
        );
    }

    #[test]
    fn transcript_bounds_and_drain_accounting_are_exact() {
        let mut transcript = Transcript::default();
        for index in 0..MAX_TRANSCRIPT_LINES + 5 {
            transcript.push(
                ProcessOutputStream::Stdout,
                Duration::from_nanos(index as u64),
                b"0123456789".to_vec(),
                ProcessOutputTerminator::Lf,
            );
        }

        assert_eq!(transcript.lines.len(), MAX_TRANSCRIPT_LINES);
        assert_eq!(transcript.dropped, 5);
        assert_eq!(transcript.bytes, MAX_TRANSCRIPT_LINES * 10);
        assert_eq!(transcript.drain(4).len(), 4);
        assert_eq!(transcript.bytes, (MAX_TRANSCRIPT_LINES - 4) * 10);
    }

    #[test]
    fn transcript_byte_bound_preserves_sequence_gaps_after_drops() {
        let mut transcript = Transcript::default();
        let chunks = MAX_TRANSCRIPT_BYTES / MAX_LINE_BYTES;
        for _ in 0..chunks {
            transcript.push(
                ProcessOutputStream::Stdout,
                Duration::ZERO,
                vec![b'x'; MAX_LINE_BYTES],
                ProcessOutputTerminator::Chunk,
            );
        }

        transcript.push(
            ProcessOutputStream::Stderr,
            Duration::ZERO,
            vec![b'x'],
            ProcessOutputTerminator::None,
        );

        assert_eq!(transcript.bytes, MAX_TRANSCRIPT_BYTES);
        assert_eq!(transcript.dropped, 1);
        assert_eq!(transcript.drain(usize::MAX).len(), chunks);

        transcript.push(
            ProcessOutputStream::Stderr,
            Duration::from_secs(1),
            b"after-drop".to_vec(),
            ProcessOutputTerminator::None,
        );

        let last = transcript
            .lines
            .back()
            .expect("retained record after drops");
        assert_eq!(last.sequence(), (chunks + 2) as u64);
        assert_eq!(last.stream(), ProcessOutputStream::Stderr);
        assert_eq!(last.elapsed(), Duration::from_secs(1));
        assert_eq!(last.bytes(), b"after-drop");
        assert_eq!(last.terminator(), ProcessOutputTerminator::None);
    }
}
