//! Worker process spawning, framed stdin/stdout IPC, HTTP serving, and
//! [`RuntimeError`].
//!
//! - [`WorkerCommand`] defines the executable, arguments, clean environment,
//!   working directory, runtime identity, and extension fingerprint used to
//!   spawn each PHP worker slot.
//! - [`WorkerRequestControl`] lets a [`RuntimeAdapter`](crate::RuntimeAdapter)
//!   send cooperative abort/disconnect signals to a running PHP request.
//! - [`serve_router`] serves an axum `Router` over TCP with `TCP_NODELAY` and
//!   [`Connection`] metadata attached for PHP.
//! - [`RuntimeError`] covers every worker startup, protocol, pool, timeout,
//!   and cleanup error.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::process::ExitStatus;
#[cfg(unix)]
use std::process::Stdio;
use std::time::Duration;

#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::Router;
use axum::serve::Listener;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::process::{Child, Command};
#[cfg(test)]
use tokio::sync::Semaphore;
use tokio::sync::{Mutex, mpsc, oneshot, watch};

use crate::TimeoutPhase;
use crate::host::HostRequestPort;
use crate::http::Connection;
#[cfg(unix)]
use crate::process::inheritance::ChildDescriptors;
use crate::process::{ProcessSignal, ProcessTopology};
#[cfg(windows)]
use crate::windows_worker::{FramePipes, JobProcess, WorkerLaunch};
use crate::worker::ResponseSequence;
#[cfg(unix)]
use crate::worker_template::{ForkedWorker, WorkerTemplate};
use crate::write_deadline::WriteDeadlineListener;
use crate::{AdmissionError, ControlError, PoolBuildError, PoolError};
#[cfg(unix)]
use ripht_php_protocol::WORKER_APPLICATION_STDOUT_FD;
#[cfg(windows)]
use ripht_php_protocol::WORKER_CHANNEL_ENV;
use ripht_php_protocol::{
    DEFAULT_FRAME_LIMIT, HOST_CALL_FRAME_LIMIT, HOST_REPLY_FRAME_LIMIT, HOST_REQUEST_FRAME_LIMIT,
    HostCallFailure, HostCallResult, HostDecision, HostRefusal, ProtocolError,
    TRACE_CONFIGURATION_FRAME_LIMIT, TraceSelectionRefusal, WorkerControlAction, WorkerIdentity,
    WorkerInit, WorkerInputFrame, WorkerReady, WorkerResponseFrame, WorkerRuntimeIdentity,
    WorkerStartupFailed, encode_frame_with_limit,
};

/// Executable, arguments, environment, and identity checks used to spawn one
/// PHP worker process.
///
/// Workers always start with a **cleared environment** so stray shell variables
/// never leak into PHP; pass everything the worker needs (such as `PHPRC` for a
/// custom `php.ini`) via [`Self::env`] or [`Self::overlay_envs`].
///
/// [`HostRuntime::start`](crate::HostRuntime::start) and
/// [`ServerBuilder`](crate::ServerBuilder) expect one `WorkerCommand` per
/// worker slot. Under [`WorkerCount::Fixed`](crate::WorkerCount::Fixed), the
/// list length must match the fixed worker count; under
/// [`WorkerCount::Auto`](crate::WorkerCount::Auto), the list length determines
/// the worker count. To trace only part of a pool, call
/// [`Self::function_tracing`] with `true` on only a subset of the commands.
#[derive(Clone)]
pub struct WorkerCommand {
    /// Worker executable.
    program: PathBuf,
    #[cfg(target_os = "macos")]
    executable_identity: Option<(u64, u64)>,
    /// Worker-mode command arguments.
    args: Vec<OsString>,
    #[cfg(unix)]
    arg0: Option<OsString>,
    /// Explicit environment passed to the worker.
    env: BTreeMap<OsString, OsString>,
    /// Optional application working directory.
    current_dir: Option<PathBuf>,
    /// Optional PHP runtime identity required during the worker handshake.
    runtime: Option<WorkerRuntimeIdentity>,
    /// Engine-extension fingerprint the worker must report; empty for none.
    extension_fingerprint: String,
    /// The template this command's workers fork from; none executes each one.
    #[cfg(unix)]
    template: Option<Arc<WorkerTemplate>>,
    process_faults: ProcessFaults,
}

#[derive(Clone, Default)]
struct ProcessFaults {
    #[cfg(test)]
    try_wait: Arc<AtomicUsize>,
    #[cfg(test)]
    kill: Arc<AtomicUsize>,
    #[cfg(test)]
    wait: Arc<AtomicUsize>,
    #[cfg(test)]
    wait_attempts: Arc<AtomicUsize>,
    #[cfg(test)]
    kill_block: Arc<ProcessBlock>,
}

#[cfg(unix)]
struct WorkerApplicationStdout {
    descriptor: OwnedFd,
}

#[cfg(unix)]
impl WorkerApplicationStdout {
    fn current() -> Result<Self, std::io::Error> {
        let stdout = std::io::stdout();

        Self::duplicate(stdout.as_fd())
    }

    fn duplicate(stdout: BorrowedFd<'_>) -> Result<Self, std::io::Error> {
        let descriptor = stdout.try_clone_to_owned()?;

        if descriptor.as_raw_fd() != WORKER_APPLICATION_STDOUT_FD {
            return Ok(Self { descriptor });
        }

        let replacement = descriptor.as_fd().try_clone_to_owned()?;

        Ok(Self {
            descriptor: replacement,
        })
    }

    fn spawn(self, command: &mut Command) -> Result<Child, std::io::Error> {
        let source = self.descriptor.as_raw_fd();
        let mut descriptors = ChildDescriptors::prepare();

        debug_assert_ne!(source, WORKER_APPLICATION_STDOUT_FD);

        // SAFETY: the callback runs after fork and before exec. It captures
        // integer descriptors and a buffer allocated before fork, and makes only
        // system calls that do not allocate.
        unsafe {
            command.pre_exec(move || {
                install_worker_application_stdout(source)?;
                descriptors.close_on_exec_above(WORKER_APPLICATION_STDOUT_FD);
                Ok(())
            });
        }

        command.spawn()
    }
}

#[cfg(unix)]
fn install_worker_application_stdout(source: RawFd) -> Result<(), std::io::Error> {
    // SAFETY: `source` is a live duplicated descriptor owned by the parent at
    // fork, and dup2 atomically replaces the child-only fixed descriptor.
    if unsafe { dup2(source, WORKER_APPLICATION_STDOUT_FD) } == -1 {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: the successful dup2 above created the child-owned destination;
    // this closes only the now-redundant child copy of `source`.
    if unsafe { close(source) } == -1 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

#[cfg(unix)]
unsafe extern "C" {
    fn dup2(old_descriptor: std::ffi::c_int, new_descriptor: std::ffi::c_int) -> std::ffi::c_int;
    fn close(descriptor: std::ffi::c_int) -> std::ffi::c_int;
}

#[cfg(test)]
struct ProcessBlock {
    enabled: AtomicBool,
    entered: Semaphore,
    release: Semaphore,
}

#[cfg(test)]
impl Default for ProcessBlock {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        }
    }
}

#[cfg(test)]
impl ProcessBlock {
    async fn enter_if_enabled(&self) {
        if !self.enabled.swap(false, Ordering::SeqCst) {
            return;
        }
        self.entered.add_permits(1);
        if let Ok(permit) = self.release.acquire().await {
            permit.forget();
        }
    }

    #[cfg(all(test, unix))]
    fn drain(semaphore: &Semaphore) {
        while let Ok(permit) = semaphore.try_acquire() {
            permit.forget();
        }
    }
}

/// A worker's process: a child the host executed, one its template forked, or
/// on Windows one the host started in its own job object.
enum WorkerProcess {
    #[cfg(unix)]
    Exec(Child),
    #[cfg(unix)]
    Forked(ForkedWorker),
    #[cfg(windows)]
    Job(JobProcess),
}

impl WorkerProcess {
    fn id(&self) -> Option<u32> {
        match self {
            #[cfg(unix)]
            Self::Exec(child) => child.id(),
            #[cfg(unix)]
            Self::Forked(worker) => Some(worker.id()),
            #[cfg(windows)]
            Self::Job(process) => Some(process.id()),
        }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self {
            #[cfg(unix)]
            Self::Exec(child) => child.try_wait(),
            #[cfg(unix)]
            Self::Forked(worker) => Ok(worker.try_wait()),
            #[cfg(windows)]
            Self::Job(process) => process.try_wait(),
        }
    }

    async fn kill(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Exec(child) => child.kill().await,
            #[cfg(unix)]
            Self::Forked(worker) => {
                worker.kill().await;
                Ok(())
            }
            #[cfg(windows)]
            Self::Job(process) => process.kill(),
        }
    }

    async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        match self {
            #[cfg(unix)]
            Self::Exec(child) => child.wait().await,
            #[cfg(unix)]
            Self::Forked(worker) => Ok(worker.wait().await),
            #[cfg(windows)]
            Self::Job(process) => process.wait().await,
        }
    }
}

/// A worker's response stream: an executed child's stdout, or the pipe a
/// forked worker writes.
type WorkerStdout = Box<dyn AsyncRead + Send + Unpin>;

/// A started worker process and its streams, before its handshake.
struct Launch<T> {
    child: WorkerProcess,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    stdout: WorkerStdout,
    /// The init frame's payload; a forked worker takes none.
    init: Option<T>,
}

impl ProcessFaults {
    #[cfg(test)]
    fn consume(counter: &AtomicUsize) -> bool {
        counter
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                if remaining == usize::MAX {
                    Some(usize::MAX)
                } else {
                    remaining.checked_sub(1)
                }
            })
            .is_ok()
    }

    fn try_wait(&self, child: &mut WorkerProcess) -> std::io::Result<Option<ExitStatus>> {
        #[cfg(test)]
        if Self::consume(&self.try_wait) {
            return Err(injected_process_error("try_wait"));
        }
        child.try_wait()
    }

    async fn kill(&self, child: &mut WorkerProcess) -> std::io::Result<()> {
        #[cfg(test)]
        self.kill_block.enter_if_enabled().await;
        #[cfg(test)]
        if Self::consume(&self.kill) {
            return Err(injected_process_error("kill"));
        }
        child.kill().await
    }

    async fn wait(&self, child: &mut WorkerProcess) -> std::io::Result<ExitStatus> {
        #[cfg(test)]
        self.wait_attempts.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        if Self::consume(&self.wait) {
            return Err(injected_process_error("wait"));
        }
        child.wait().await
    }
}

#[cfg(all(test, unix))]
#[derive(Clone, Default)]
pub(crate) struct ProcessFaultControl(ProcessFaults);

#[cfg(all(test, unix))]
pub(crate) struct ProcessKillBlockGuard {
    block: Arc<ProcessBlock>,
    released: bool,
}

#[cfg(all(test, unix))]
impl ProcessKillBlockGuard {
    pub(crate) async fn wait_until_blocked(&self) {
        if let Ok(permit) = self.block.entered.acquire().await {
            permit.forget();
        }
    }

    pub(crate) fn release(mut self) {
        self.release_once();
    }

    fn release_once(&mut self) {
        if self.released {
            return;
        }
        self.block.enabled.store(false, Ordering::SeqCst);
        self.block.release.add_permits(1);
        self.released = true;
    }
}

#[cfg(all(test, unix))]
impl Drop for ProcessKillBlockGuard {
    fn drop(&mut self) {
        self.release_once();
    }
}

#[cfg(all(test, unix))]
impl ProcessFaultControl {
    pub(crate) fn block_next_kill(&self) -> ProcessKillBlockGuard {
        ProcessBlock::drain(&self.0.kill_block.entered);
        ProcessBlock::drain(&self.0.kill_block.release);
        self.0.kill_block.enabled.store(true, Ordering::SeqCst);
        ProcessKillBlockGuard {
            block: Arc::clone(&self.0.kill_block),
            released: false,
        }
    }

    pub(crate) fn fail_persistently(&self, try_wait: bool, kill: bool, wait: bool) {
        self.0
            .try_wait
            .store(if try_wait { usize::MAX } else { 0 }, Ordering::SeqCst);
        self.0
            .kill
            .store(if kill { usize::MAX } else { 0 }, Ordering::SeqCst);
        self.0
            .wait
            .store(if wait { usize::MAX } else { 0 }, Ordering::SeqCst);
    }

    pub(crate) fn release(&self) {
        self.0.try_wait.store(0, Ordering::SeqCst);
        self.0.kill.store(0, Ordering::SeqCst);
        self.0.wait.store(0, Ordering::SeqCst);
    }

    pub(crate) fn wait_attempts(&self) -> usize {
        self.0.wait_attempts.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
fn injected_process_error(operation: &str) -> std::io::Error {
    std::io::Error::other(format!("injected process {operation} failure"))
}

impl WorkerCommand {
    /// Creates a hermetic worker command for a nonempty absolute executable path.
    ///
    /// Workers inherit no ambient environment. Callers must add every required
    /// environment value explicitly with [`Self::env`].
    ///
    /// # Errors
    ///
    /// - [`RuntimeError::MissingProgram`] — `program` is empty.
    /// - [`RuntimeError::ProgramMustBeAbsolute`] — `program` is a relative
    ///   path. Workers spawn with a cleared environment and possibly a
    ///   changed working directory, so only absolute paths are accepted.
    pub fn new(program: PathBuf) -> Result<Self, RuntimeError> {
        if program.as_os_str().is_empty() {
            return Err(RuntimeError::MissingProgram);
        }

        if !program.is_absolute() {
            return Err(RuntimeError::ProgramMustBeAbsolute);
        }

        Ok(Self {
            program,
            #[cfg(target_os = "macos")]
            executable_identity: None,
            args: Vec::new(),
            #[cfg(unix)]
            arg0: None,
            env: BTreeMap::new(),
            current_dir: None,
            runtime: None,
            extension_fingerprint: String::new(),
            #[cfg(unix)]
            template: None,
            process_faults: ProcessFaults::default(),
        })
    }

    /// Refuses to start another worker if the executable path changes identity.
    #[cfg(target_os = "macos")]
    pub fn pin_executable(mut self) -> Result<Self, RuntimeError> {
        use std::os::unix::fs::MetadataExt;
        let metadata = self.program.metadata().map_err(RuntimeError::Io)?;
        self.executable_identity = Some((metadata.dev(), metadata.ino()));
        Ok(self)
    }

    /// Creates a hermetic worker command from a validated runtime bundle.
    ///
    /// The bundle owns path and digest validation; callers cannot substitute
    /// an arbitrary worker path while retaining the profile identity. A Windows
    /// worker keeps the host's `SystemRoot`, without which PHP's curl extension
    /// fails to start.
    #[cfg(all(
        feature = "runtime-bundle",
        any(target_os = "macos", target_os = "linux", windows)
    ))]
    pub fn from_php_build(bundle: &crate::PhpBuild) -> Result<Self, RuntimeError> {
        let profile = bundle.metadata();
        let program = bundle.root().join(profile.artifacts().worker().as_str());
        let runtime_identity = WorkerRuntimeIdentity::try_new(
            profile.runtime_fingerprint(),
            profile.php_version(),
            profile
                .extensions()
                .iter()
                .map(|extension| extension.name().to_string())
                .collect(),
        )
        .expect("validated runtime profile must produce a canonical worker identity");
        let command = Self::new(program)?
            .current_dir(bundle.root().to_path_buf())
            .runtime_identity(runtime_identity);
        #[cfg(windows)]
        let command = match std::env::var_os("SystemRoot") {
            Some(root) => command.env("SystemRoot", root),
            None => command,
        };
        Ok(command)
    }

    /// Appends one worker-mode argument.
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Sets the argument the worker sees as the program name.
    #[cfg(unix)]
    pub fn arg0(mut self, arg0: impl Into<OsString>) -> Self {
        self.arg0 = Some(arg0.into());
        self
    }

    /// The environment this command will spawn with.
    ///
    /// Workers spawn with a cleared environment, so this map is the whole of
    /// what a worker process will see.
    #[must_use]
    pub fn environment(&self) -> &BTreeMap<OsString, OsString> {
        &self.env
    }

    /// Adds one explicit worker environment value.
    pub fn env(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        insert_environment(&mut self.env, name.into(), value.into());
        self
    }

    /// Requests function-observer registration before the worker starts PHP.
    ///
    /// The worker bootstrap must honor
    /// `ripht_php_worker::trace_observer_requested` while constructing its
    /// `ripht_php_sapi::SapiConfig`. A worker that does not honor the request
    /// stays serviceable and reports a typed refusal when it receives a trace
    /// selection.
    pub fn function_tracing(mut self, enabled: bool) -> Self {
        if enabled {
            insert_environment(
                &mut self.env,
                ripht_php_protocol::WORKER_TRACE_ENV.into(),
                ripht_php_protocol::WORKER_TRACE_TOKEN.into(),
            );
        } else {
            self.env
                .remove(std::ffi::OsStr::new(ripht_php_protocol::WORKER_TRACE_ENV));
        }

        self
    }

    /// Whether the worker starts PHP with the function observer.
    pub(crate) fn traces(&self) -> bool {
        self.env
            .contains_key(std::ffi::OsStr::new(ripht_php_protocol::WORKER_TRACE_ENV))
    }

    /// Replaces the complete explicit worker environment.
    pub fn replace_envs<I, K, V>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        self.env.clear();

        for (name, value) in values {
            insert_environment(&mut self.env, name.into(), value.into());
        }

        self
    }

    /// Overlays explicit worker environment values.
    pub fn overlay_envs<I, K, V>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        for (name, value) in values {
            insert_environment(&mut self.env, name.into(), value.into());
        }

        self
    }

    /// Sets the worker application directory.
    pub fn current_dir(mut self, path: PathBuf) -> Self {
        self.current_dir = Some(path);
        self
    }

    /// Requires the worker to report an exact static PHP runtime identity.
    pub fn runtime_identity(mut self, identity: WorkerRuntimeIdentity) -> Self {
        self.runtime = Some(identity);
        self
    }

    /// Requires the worker to report exactly this engine-extension fingerprint.
    ///
    /// The worker announces its fingerprint in the handshake
    /// (`WorkerReady::extensions`), and the host compares it byte for byte with
    /// this value before the worker serves a request. A worker whose
    /// fingerprint differs is stopped and reaped, and the spawn fails with
    /// [`RuntimeError::ExtensionMismatch`]. The string is opaque to the host:
    /// its form belongs to whatever produced it on both sides. The default,
    /// an empty string, requires a worker that links no extensions, which is
    /// what a worker that never sets a fingerprint announces.
    pub fn extension_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.extension_fingerprint = fingerprint.into();
        self
    }

    /// The engine-extension fingerprint this command requires of its worker.
    ///
    /// Empty when the command requires a worker with no extensions.
    #[must_use]
    pub fn expected_extension_fingerprint(&self) -> &str {
        &self.extension_fingerprint
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_process_failures(self, try_wait: usize, kill: usize, wait: usize) -> Self {
        self.process_faults
            .try_wait
            .store(try_wait, Ordering::SeqCst);
        self.process_faults.kill.store(kill, Ordering::SeqCst);
        self.process_faults.wait.store(wait, Ordering::SeqCst);
        self
    }

    /// Forks this command's workers from `template`.
    #[cfg(unix)]
    pub(crate) fn fork_from(mut self, template: Arc<WorkerTemplate>) -> Self {
        self.template = Some(template);
        self
    }

    /// Refuses a pinned executable that was replaced since the command pinned
    /// it.
    pub(crate) fn check_executable(&self) -> Result<(), RuntimeError> {
        #[cfg(target_os = "macos")]
        if let Some(expected) = self.executable_identity {
            use std::os::unix::fs::MetadataExt;
            if !self
                .program
                .metadata()
                .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == expected)
            {
                return Err(RuntimeError::WorkerExecutableChanged(self.program.clone()));
            }
        }

        Ok(())
    }

    /// The template this command's workers fork from, if any.
    #[cfg(unix)]
    pub(crate) fn template(&self) -> Option<&Arc<WorkerTemplate>> {
        self.template.as_ref()
    }

    /// Reports whether both commands start the same process, so their workers
    /// can fork from one template.
    #[cfg(unix)]
    pub(crate) fn starts_like(&self, other: &Self) -> bool {
        self.program == other.program
            && self.args == other.args
            && self.arg0 == other.arg0
            && self.env == other.env
            && self.current_dir == other.current_dir
    }

    /// The process this command starts, before its standard streams are set.
    #[cfg(unix)]
    pub(crate) fn process(&self) -> Command {
        let mut process = Command::new(&self.program);
        process
            .args(&self.args)
            .env_clear()
            .envs(&self.env)
            .kill_on_drop(true)
            .stderr(Stdio::inherit());

        #[cfg(unix)]
        if let Some(arg0) = &self.arg0 {
            process.arg0(arg0);
        }

        if let Some(current_dir) = self.current_dir.as_ref() {
            process.current_dir(current_dir);
        }

        process
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_process_fault_control(mut self, control: &ProcessFaultControl) -> Self {
        self.process_faults = control.0.clone();
        self
    }
}

fn insert_environment(
    environment: &mut BTreeMap<OsString, OsString>,
    name: OsString,
    value: OsString,
) {
    #[cfg(windows)]
    if let Some(existing) = environment
        .keys()
        .find(|existing| windows_environment_names_equal(existing, &name))
        .cloned()
    {
        environment.remove(&existing);
    }

    environment.insert(name, value);
}

#[cfg(windows)]
fn windows_environment_names_equal(left: &OsString, right: &OsString) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{
        CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal,
    };

    let left = left.encode_wide().collect::<Vec<_>>();
    let right = right.encode_wide().collect::<Vec<_>>();

    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return left == right;
    };

    // SAFETY: both pointers remain valid for the checked slice lengths, and
    // CompareStringOrdinal does not retain either pointer.
    let result =
        unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) };

    match result {
        CSTR_EQUAL => true,
        CSTR_LESS_THAN | CSTR_GREATER_THAN => false,
        _ => panic!(
            "comparing Windows environment names failed: {}",
            std::io::Error::last_os_error()
        ),
    }
}

#[cfg(all(test, windows))]
mod windows_environment_tests {
    use std::os::windows::ffi::OsStringExt;

    use super::*;

    #[test]
    fn worker_environment_uses_windows_native_name_comparison() {
        let first_surrogate = OsString::from_wide(&[0xd800, b'a' as u16]);
        let later_surrogate = OsString::from_wide(&[0xd800, b'A' as u16]);
        let command = WorkerCommand::new(PathBuf::from(r"C:\true.exe"))
            .expect("command")
            .env("Päth", "first")
            .env("PÄTH", "second")
            .env(first_surrogate, "first")
            .env(later_surrogate.clone(), "second");

        assert_eq!(command.environment().len(), 2);
        assert_eq!(
            command.environment().get(&later_surrogate),
            Some(&OsString::from("second"))
        );
    }
}

impl std::fmt::Debug for WorkerCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkerCommand")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("current_dir", &self.current_dir)
            .field("runtime", &self.runtime)
            .finish()
    }
}

/// How long a worker may keep serving requests before its process tree is
/// re-read.
///
/// The read is the expensive half of this feature and the only one that is not
/// on a teardown path, so its cadence is the whole steady-state cost of
/// carrying it: one process census per worker per interval, and only while
/// that worker is actually serving. Five seconds keeps that cost small beside
/// the request work it rides along with, while bounding the window in which a
/// fork can appear and its parent can die before anything recorded the child.
const DESCENDANT_READ_INTERVAL: Duration = Duration::from_secs(5);

/// A worker's process tree, remembered while the worker is provably alive.
///
/// Nothing here is discovered during teardown, because by then there is nothing
/// left to discover: a worker's children reparent to init the instant it dies,
/// and the parent links that identify them as *this* worker's descendants
/// vanish with it. So the set is read ahead of time and consulted afterwards.
/// Every member carries the start token it was read with, which is what lets a
/// signal name one exact process instead of whatever now answers to that PID.
#[derive(Clone, Default)]
struct WorkerDescendants {
    topology: Option<ProcessTopology>,
    read_at: Option<tokio::time::Instant>,
}

impl WorkerDescendants {
    /// Reads the tree, adding anything forked since the previous read.
    ///
    /// Costs one full process census. Parent links are the only portable way to
    /// prove descent, and they can only be walked across the whole table, so
    /// this is deliberately kept off every hot path. A failed read leaves the
    /// previously known members intact rather than forgetting them.
    fn read(&mut self, root_pid: NonZeroU32) {
        self.read_at = Some(tokio::time::Instant::now());

        match self.topology.as_mut() {
            Some(topology) => {
                let _ = topology.refresh_descendants();
            }
            None => self.topology = ProcessTopology::capture_descendants(root_pid.get()).ok(),
        }
    }

    /// Reports whether the tree has gone unread for a full interval.
    fn is_read_due(&self, now: tokio::time::Instant) -> bool {
        self.read_at.is_none_or(|read_at| {
            now.saturating_duration_since(read_at) >= DESCENDANT_READ_INTERVAL
        })
    }

    /// Kills every remembered member that still carries its recorded identity.
    ///
    /// A descendant is not this process's child, so there is no status to wait
    /// for and no way to observe a polite request being ignored. The worker
    /// that owned the tree has already had its full grace window to shut the
    /// tree down itself; anything still answering here outlived its parent and
    /// gets no second one. Members that exited, and PIDs that were recycled
    /// into some unrelated process, are refused by the identity check inside
    /// the signal rather than filtered here.
    fn reap(&self) {
        let Some(topology) = self.topology.as_ref() else {
            return;
        };

        let _ = topology.signal_all(ProcessSignal::Kill);
    }
}

/// Re-reads a worker's process tree without blocking the reactor.
///
/// A census is milliseconds of synchronous work; running it on a reactor thread
/// would stall every other connection that thread is driving. The set is cloned
/// across the boundary so a runtime that refuses the blocking task leaves the
/// known members untouched.
async fn read_descendants(descendants: &mut WorkerDescendants, root_pid: NonZeroU32) {
    let mut pending = descendants.clone();

    if let Ok(read) = tokio::task::spawn_blocking(move || {
        pending.read(root_pid);
        pending
    })
    .await
    {
        *descendants = read;
    }
}

/// The status PHP's `_exit` reports when a request crosses its hard memory
/// limit, which ends the whole worker process (`Zend/zend_alloc.c`).
const PHP_HARD_MEMORY_LIMIT_EXIT: i32 = 137;

/// Exact supervised child process and framed transport.
pub(crate) struct ChildWorker {
    identity: WorkerIdentity,
    child: WorkerProcess,
    input: WorkerInputWriter,
    input_owner: Option<tokio::task::JoinHandle<()>>,
    stdout: WorkerStdout,
    live: bool,
    process_faults: ProcessFaults,
    descendants: WorkerDescendants,
    trace_state: Arc<Mutex<Option<u64>>>,
}

/// Widens `kill_on_drop` from the direct child to the tree it started.
///
/// Every teardown path in this crate ends by dropping the handle — a clean
/// stop, a forced stop, a worker that died on its own, and a slot actor that
/// panicked all converge here — so this is the one place that cannot be
/// forgotten. It runs before the fields drop, so the worker is still holding
/// its children when they are signaled and cannot fork more of them.
impl Drop for ChildWorker {
    fn drop(&mut self) {
        self.descendants.reap();
    }
}

#[derive(Clone)]
struct WorkerInputWriter {
    commands: mpsc::Sender<WorkerInputCommand>,
}

/// Exact-worker handle for writing trace configuration while PHP is busy.
///
/// The shared generation lock orders each configuration frame against the
/// next request frame on the same input writer. A generation belongs to at
/// most one request boundary: `ChildWorker::execute` takes it only after its
/// request frame has been written.
#[derive(Clone)]
pub(crate) struct WorkerTraceConfigurator {
    identity: WorkerIdentity,
    input: WorkerInputWriter,
    pending_generation: Arc<Mutex<Option<u64>>>,
}

impl WorkerTraceConfigurator {
    pub(crate) async fn configure(
        &self,
        expected: WorkerIdentity,
        generation: u64,
        bytes: Vec<u8>,
    ) -> Result<(), RuntimeError> {
        if self.identity != expected {
            return Err(RuntimeError::TraceSelectionDelivery {
                generation,
                failed_slots: vec![expected.slot_id()],
            });
        }

        let mut pending = self.pending_generation.lock().await;
        self.input.configure(bytes).await?;
        *pending = Some(generation);

        Ok(())
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn pending_generation(&self) -> Option<u64> {
        *self.pending_generation.lock().await
    }
}

const WORKER_INPUT_CAPACITY: usize = 8;

impl WorkerInputWriter {
    fn spawn<W: AsyncWrite + Unpin + Send + 'static>(
        stdin: W,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (commands, receiver) = mpsc::channel(WORKER_INPUT_CAPACITY);
        let owner = tokio::spawn(run_worker_input(stdin, receiver));

        (Self { commands }, owner)
    }

    async fn start_request<T: Serialize>(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
        frame: &T,
    ) -> Result<(), RuntimeError> {
        let bytes = encode_frame(frame)?;
        let (result, response) = oneshot::channel();

        self.send(WorkerInputCommand::Start {
            request_id,
            identity,
            bytes,
            result,
        })
        .await?;

        response
            .await
            .map_err(|_| RuntimeError::InputWriterClosed)?
    }

    async fn control(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
        action: WorkerControlAction,
    ) -> Result<(), RuntimeError> {
        let bytes = encode_frame(&WorkerInputFrame::<()>::control(
            request_id, identity, action,
        ))?;
        let (result, response) = oneshot::channel();

        self.send(WorkerInputCommand::Control {
            request_id,
            identity,
            bytes,
            result,
        })
        .await?;

        response
            .await
            .map_err(|_| RuntimeError::InputWriterClosed)?
    }

    /// Writes one encoded host reply or host call reply to the worker that owns
    /// the active request.
    ///
    /// The frame is encoded into a single buffer by the caller and written
    /// whole by the input owner, so it cannot interleave with a control or
    /// request frame.
    async fn host_reply(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
        bytes: Vec<u8>,
    ) -> Result<(), RuntimeError> {
        let (result, response) = oneshot::channel();

        self.send(WorkerInputCommand::HostReply {
            request_id,
            identity,
            bytes,
            result,
        })
        .await?;

        response
            .await
            .map_err(|_| RuntimeError::InputWriterClosed)?
    }

    async fn configure(&self, bytes: Vec<u8>) -> Result<(), RuntimeError> {
        let (result, response) = oneshot::channel();

        self.send(WorkerInputCommand::Configure { bytes, result })
            .await?;

        response
            .await
            .map_err(|_| RuntimeError::InputWriterClosed)?
    }

    async fn deactivate(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
    ) -> Result<(), RuntimeError> {
        let (result, response) = oneshot::channel();

        self.send(WorkerInputCommand::Deactivate {
            request_id,
            identity,
            result,
        })
        .await?;

        response
            .await
            .map_err(|_| RuntimeError::InputWriterClosed)?
    }

    async fn close(&self) {
        let (result, response) = oneshot::channel();

        if self.send(WorkerInputCommand::Close(result)).await.is_ok() {
            let _ = response.await;
        }
    }

    async fn send(&self, command: WorkerInputCommand) -> Result<(), RuntimeError> {
        self.commands
            .send(command)
            .await
            .map_err(|_| RuntimeError::InputWriterClosed)
    }

    #[cfg(all(test, unix))]
    async fn pause(&self) -> Result<(oneshot::Receiver<()>, oneshot::Sender<()>), RuntimeError> {
        let (entered, entered_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();

        self.send(WorkerInputCommand::Pause {
            entered,
            release: release_rx,
        })
        .await?;

        Ok((entered_rx, release))
    }
}

enum WorkerInputCommand {
    Start {
        request_id: u64,
        identity: WorkerIdentity,
        bytes: Vec<u8>,
        result: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Control {
        request_id: u64,
        identity: WorkerIdentity,
        bytes: Vec<u8>,
        result: oneshot::Sender<Result<(), RuntimeError>>,
    },
    HostReply {
        request_id: u64,
        identity: WorkerIdentity,
        bytes: Vec<u8>,
        result: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Configure {
        bytes: Vec<u8>,
        result: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Deactivate {
        request_id: u64,
        identity: WorkerIdentity,
        result: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Close(oneshot::Sender<()>),
    #[cfg(all(test, unix))]
    Pause {
        entered: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    },
}

async fn run_worker_input<W: AsyncWrite + Unpin>(
    mut stdin: W,
    mut commands: mpsc::Receiver<WorkerInputCommand>,
) {
    let mut active = None;

    while let Some(command) = commands.recv().await {
        match command {
            WorkerInputCommand::Start {
                request_id,
                identity,
                bytes,
                result,
            } => {
                if active.is_some() {
                    let _ = result.send(Err(RuntimeError::RequestControlActive));
                    continue;
                }

                if let Err(error) = write_encoded_frame(&mut stdin, &bytes).await {
                    let _ = result.send(Err(error));
                    return;
                }

                active = Some((request_id, identity));
                let _ = result.send(Ok(()));
            }
            WorkerInputCommand::Control {
                request_id,
                identity,
                bytes,
                result,
            }
            | WorkerInputCommand::HostReply {
                request_id,
                identity,
                bytes,
                result,
            } => {
                if active != Some((request_id, identity)) {
                    let _ = result.send(Err(RuntimeError::RequestControlInactive));
                    continue;
                }

                if let Err(error) = write_encoded_frame(&mut stdin, &bytes).await {
                    let _ = result.send(Err(error));
                    return;
                }

                let _ = result.send(Ok(()));
            }
            WorkerInputCommand::Configure { bytes, result } => {
                if let Err(error) = write_encoded_frame(&mut stdin, &bytes).await {
                    let _ = result.send(Err(error));
                    return;
                }

                let _ = result.send(Ok(()));
            }
            WorkerInputCommand::Deactivate {
                request_id,
                identity,
                result,
            } => {
                if active != Some((request_id, identity)) {
                    let _ = result.send(Err(RuntimeError::RequestControlInactive));
                    continue;
                }

                active = None;
                let _ = result.send(Ok(()));
            }
            WorkerInputCommand::Close(result) => {
                let _ = result.send(());
                return;
            }
            #[cfg(all(test, unix))]
            WorkerInputCommand::Pause { entered, release } => {
                let _ = entered.send(());
                let _ = release.await;
            }
        }
    }
}

#[derive(Clone)]
/// Handle for sending cooperative cancel/disconnect notices to one in-flight
/// PHP request (for example telling PHP the client disconnected on an SSE stream).
pub struct WorkerRequestControl {
    request_id: u64,
    identity: WorkerIdentity,
    input: WorkerInputWriter,
}

impl WorkerRequestControl {
    /// Returns the request receiving controls from this handle.
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Sends one request-scoped action through the serialized worker input pipe.
    ///
    /// # Errors
    ///
    /// - [`RuntimeError::Protocol`] — the control frame failed JSON encoding
    ///   or exceeds the frame limit.
    /// - [`RuntimeError::RequestControlInactive`] — the request no longer
    ///   owns the active input epoch.
    /// - [`RuntimeError::InputWriterClosed`] — the dedicated worker input
    ///   owner is gone.
    /// - [`RuntimeError::Io`] — writing the frame to worker stdin failed.
    pub async fn send(&self, action: WorkerControlAction) -> Result<(), RuntimeError> {
        self.input
            .control(self.request_id, self.identity, action)
            .await
    }
}

/// Where [`ChildWorker::execute`] delivers what a request's worker produces.
pub(crate) struct RequestSinks<'a> {
    /// Receives each validated response frame.
    pub(crate) frames: mpsc::Sender<WorkerResponseFrame>,
    /// Receives the request-bound control handle once the request is written.
    pub(crate) control: Option<oneshot::Sender<WorkerRequestControl>>,
    /// Answers the worker's host requests; `None` refuses them as unsupported.
    pub(crate) host_port: Option<&'a HostRequestPort>,
}

pub(crate) struct SpawnFailure {
    error: RuntimeError,
    retained: Option<FailedSpawnChild>,
}

impl SpawnFailure {
    pub(crate) fn into_parts(self) -> (RuntimeError, Option<FailedSpawnChild>) {
        (self.error, self.retained)
    }
}

pub(crate) struct FailedSpawnChild {
    identity: Option<WorkerIdentity>,
    child: WorkerProcess,
    live: bool,
    process_faults: ProcessFaults,
    descendants: WorkerDescendants,
}

/// A worker that never finished its handshake still ran, and anything it forked
/// while it was running outlives it exactly the same way.
impl Drop for FailedSpawnChild {
    fn drop(&mut self) {
        self.descendants.reap();
    }
}

impl FailedSpawnChild {
    pub(crate) fn identity(&self) -> Option<WorkerIdentity> {
        self.identity
    }

    pub(crate) fn is_live(&self) -> bool {
        self.live
    }

    pub(crate) async fn stop(&mut self) -> Result<(), RuntimeError> {
        if let Some(identity) = self.identity.filter(|_| self.live) {
            self.descendants.read(identity.pid());
        }
        reap_failed_spawn(&mut self.child, &self.process_faults).await?;
        self.live = false;

        Ok(())
    }
}

impl ChildWorker {
    #[cfg(all(test, unix))]
    pub(crate) fn from_test_child(
        mut child: Child,
        slot_id: u32,
        generation: NonZeroU64,
        command: &WorkerCommand,
    ) -> Result<Self, RuntimeError> {
        let pid = child
            .id()
            .and_then(NonZeroU32::new)
            .ok_or(RuntimeError::MissingPid)?;
        let stdin = child.stdin.take().ok_or(RuntimeError::MissingStdin)?;
        let stdout = child.stdout.take().ok_or(RuntimeError::MissingStdout)?;
        let (input, input_owner) = WorkerInputWriter::spawn(stdin);
        let trace_state = Arc::new(Mutex::new(None));
        let mut descendants = WorkerDescendants::default();
        descendants.read(pid);

        Ok(Self {
            identity: WorkerIdentity::new(slot_id, generation, pid),
            child: WorkerProcess::Exec(child),
            input,
            input_owner: Some(input_owner),
            stdout: Box::new(stdout),
            live: true,
            process_faults: command.process_faults.clone(),
            descendants,
            trace_state,
        })
    }

    /// Spawns and validates one exact worker generation handshake.
    pub(crate) async fn spawn<T: Serialize>(
        command: &WorkerCommand,
        slot_id: u32,
        generation: NonZeroU64,
        payload: T,
        timeout: Duration,
    ) -> Result<Self, Box<SpawnFailure>> {
        Self::spawn_until(
            command,
            slot_id,
            generation,
            payload,
            timeout,
            std::future::pending(),
        )
        .await
    }

    pub(crate) async fn spawn_until<T: Serialize>(
        command: &WorkerCommand,
        slot_id: u32,
        generation: NonZeroU64,
        payload: T,
        timeout: Duration,
        cancelled: impl std::future::Future<Output = ()>,
    ) -> Result<Self, Box<SpawnFailure>> {
        tokio::pin!(cancelled);
        tokio::select! {
            biased;
            () = &mut cancelled => return Err(Box::new(SpawnFailure {
                error: RuntimeError::StartupInterrupted,
                retained: None,
            })),
            () = std::future::ready(()) => {}
        }
        let deadline = crate::lifecycle::tokio_deadline_after(tokio::time::Instant::now(), timeout)
            .map_err(|_| SpawnFailure {
                error: RuntimeError::DeadlineOverflow(TimeoutPhase::Startup),
                retained: None,
            })?;
        command.check_executable().map_err(|error| SpawnFailure {
            error,
            retained: None,
        })?;
        #[cfg(unix)]
        if let Some(template) = command.template.as_ref() {
            let forked = tokio::select! {
                biased;
                () = &mut cancelled => Err(RuntimeError::StartupInterrupted),
                result = tokio::time::timeout_at(
                    deadline,
                    template.fork(command, slot_id, generation, &payload),
                ) => result.map_err(|_| RuntimeError::StartupTimeout).and_then(|result| result),
            };
            let launch = forked.map_err(|error| SpawnFailure {
                error,
                retained: None,
            })?;

            let launch = Launch::<T> {
                child: WorkerProcess::Forked(launch.process),
                stdin: Box::new(launch.stdin),
                stdout: Box::new(launch.stdout),
                init: None,
            };

            return Self::handshake(command, slot_id, generation, launch, deadline, cancelled)
                .await;
        }

        #[cfg(unix)]
        let launch = Self::launch_unix(command, payload)?;
        #[cfg(windows)]
        let launch = Self::launch_windows(command, payload).await?;

        Self::handshake(command, slot_id, generation, launch, deadline, cancelled).await
    }

    /// Executes the worker with frames on its stdin and stdout, and the host's
    /// stdout on the protocol's private application-stdout descriptor.
    #[cfg(unix)]
    fn launch_unix<T>(command: &WorkerCommand, payload: T) -> Result<Launch<T>, Box<SpawnFailure>> {
        let mut process = command.process();
        process.stdin(Stdio::piped()).stdout(Stdio::piped());

        let worker_stdout = WorkerApplicationStdout::current().map_err(|error| SpawnFailure {
            error: RuntimeError::WorkerApplicationStdout(error),
            retained: None,
        })?;
        let child = worker_stdout.spawn(&mut process);
        let mut child = child.map_err(|error| SpawnFailure {
            error: RuntimeError::from(error),
            retained: None,
        })?;
        let (stdin, stdout) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => (stdin, stdout),
            (stdin, _) => {
                return Err(Box::new(SpawnFailure {
                    error: if stdin.is_none() {
                        RuntimeError::MissingStdin
                    } else {
                        RuntimeError::MissingStdout
                    },
                    retained: Some(FailedSpawnChild {
                        identity: None,
                        child: WorkerProcess::Exec(child),
                        live: true,
                        process_faults: command.process_faults.clone(),
                        descendants: WorkerDescendants::default(),
                    }),
                }));
            }
        };

        Ok(Launch {
            child: WorkerProcess::Exec(child),
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            init: Some(payload),
        })
    }

    /// Starts the worker in its own job object with frames on two named pipes,
    /// named to it by [`WORKER_CHANNEL_ENV`]. Its stdout is the host's stdout.
    #[cfg(windows)]
    async fn launch_windows<T>(
        command: &WorkerCommand,
        payload: T,
    ) -> Result<Launch<T>, Box<SpawnFailure>> {
        let failure = |error: std::io::Error| SpawnFailure {
            error: RuntimeError::from(error),
            retained: None,
        };
        let pipes = FramePipes::create().await.map_err(failure)?;
        let mut env = command.env.clone();
        insert_environment(
            &mut env,
            OsString::from(WORKER_CHANNEL_ENV),
            pipes.channel_value(),
        );
        let launch = WorkerLaunch {
            program: &command.program,
            args: &command.args,
            env: &env,
            current_dir: command.current_dir.as_deref(),
        };
        let child = JobProcess::spawn(&launch, &pipes.client_handles()).map_err(failure)?;
        // The host's copies of the client ends close here, so a worker that
        // exits ends both streams.
        let (requests, responses) = pipes.into_host_ends();

        Ok(Launch {
            child: WorkerProcess::Job(child),
            stdin: Box::new(requests),
            stdout: Box::new(responses),
            init: Some(payload),
        })
    }

    /// Reads a started worker's handshake, writing its init frame first when
    /// it takes one.
    async fn handshake<T: Serialize>(
        command: &WorkerCommand,
        slot_id: u32,
        generation: NonZeroU64,
        launch: Launch<T>,
        deadline: tokio::time::Instant,
        mut cancelled: std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
    ) -> Result<Self, Box<SpawnFailure>> {
        let Launch {
            child,
            mut stdin,
            mut stdout,
            init,
        } = launch;
        let expected_identity = child
            .id()
            .and_then(NonZeroU32::new)
            .map(|pid| WorkerIdentity::new(slot_id, generation, pid));
        let setup = async {
            let identity = expected_identity.ok_or(RuntimeError::MissingPid)?;

            if let Some(payload) = init {
                write_frame_async(&mut stdin, &WorkerInit::new(slot_id, generation, payload))
                    .await?;
            }
            let ready = read_handshake(&mut stdout, identity).await?;
            let identity = ready
                .validate(slot_id, generation, identity.pid())
                .map_err(RuntimeError::from_wire_protocol)?;
            let actual_runtime = ready.runtime;
            if let Some(expected) = command.runtime.as_ref()
                && actual_runtime != *expected
            {
                return Err(RuntimeError::WorkerRuntimeMismatch {
                    expected: Box::new(expected.clone()),
                    actual: Box::new(actual_runtime),
                });
            }
            if ready.extensions != command.extension_fingerprint {
                return Err(RuntimeError::ExtensionMismatch {
                    expected: command.extension_fingerprint.clone(),
                    actual: ready.extensions,
                });
            }

            Ok::<_, RuntimeError>((identity, stdin, stdout))
        };
        let setup = tokio::select! {
            biased;
            () = &mut cancelled => Err(RuntimeError::StartupInterrupted),
            result = tokio::time::timeout_at(deadline, setup) =>
                result.map_err(|_| RuntimeError::StartupTimeout).and_then(|result| result),
        };
        let (identity, stdin, stdout) = match setup {
            Ok(parts) => parts,
            Err(error) => {
                let mut descendants = WorkerDescendants::default();
                if let Some(expected) = expected_identity {
                    read_descendants(&mut descendants, expected.pid()).await;
                }

                return Err(Box::new(SpawnFailure {
                    error,
                    retained: Some(FailedSpawnChild {
                        identity: expected_identity,
                        child,
                        live: true,
                        process_faults: command.process_faults.clone(),
                        descendants,
                    }),
                }));
            }
        };

        let (input, input_owner) = WorkerInputWriter::spawn(stdin);
        let trace_state = Arc::new(Mutex::new(None));
        // Read the tree only once the handshake has landed. A worker that forks
        // during its own startup — a PHP application that brings up its own
        // process manager, say — has already done so by the time it reports
        // ready, so this one read covers a case that a read taken at fork time
        // would always be too early to see.
        let mut descendants = WorkerDescendants::default();
        read_descendants(&mut descendants, identity.pid()).await;

        Ok(Self {
            identity,
            child,
            input,
            input_owner: Some(input_owner),
            stdout,
            live: true,
            process_faults: command.process_faults.clone(),
            descendants,
            trace_state,
        })
    }

    /// Returns the exact live child identity.
    pub(crate) fn identity(&self) -> WorkerIdentity {
        self.identity
    }

    /// Roll epoch of the template this worker was forked from; `None` for an
    /// executed worker.
    pub(crate) fn template_epoch(&self) -> Option<u64> {
        match &self.child {
            #[cfg(unix)]
            WorkerProcess::Exec(_) => None,
            #[cfg(unix)]
            WorkerProcess::Forked(worker) => Some(worker.epoch()),
            #[cfg(windows)]
            WorkerProcess::Job(_) => None,
        }
    }

    pub(crate) fn trace_configurator(&self) -> WorkerTraceConfigurator {
        WorkerTraceConfigurator {
            identity: self.identity,
            input: self.input.clone(),
            pending_generation: Arc::clone(&self.trace_state),
        }
    }

    /// Reports whether this exact child still requires termination or reaping.
    pub(crate) fn is_live(&self) -> bool {
        self.live
    }

    /// Reports whether this worker's process tree has gone unread long enough
    /// to be worth another census.
    pub(crate) fn is_descendant_read_due(&self) -> bool {
        self.live && self.descendants.is_read_due(tokio::time::Instant::now())
    }

    /// Re-reads this worker's process tree without stalling the reactor.
    pub(crate) async fn read_descendants(&mut self) {
        read_descendants(&mut self.descendants, self.identity.pid()).await;
    }

    /// Sends one worker-scoped trace selection to this exact generation.
    pub(crate) async fn configure_trace(
        &mut self,
        generation: u64,
        bytes: Vec<u8>,
    ) -> Result<(), RuntimeError> {
        self.trace_configurator()
            .configure(self.identity, generation, bytes)
            .await
    }

    /// Re-reads this worker's process tree on the calling thread.
    ///
    /// Teardown reads stay inline deliberately. [`Self::stop`] documents that a
    /// zero-grace stop signals before every await it takes, and moving this
    /// read onto the blocking pool would put a thread hand-off in front of that
    /// signal — turning a bounded stretch of CPU into an unbounded scheduling
    /// wait, on the one path whose whole contract is that it does not wait.
    fn read_descendants_before_teardown(&mut self) {
        self.descendants.read(self.identity.pid());
    }

    /// Executes one request and forwards each validated frame to the caller.
    ///
    /// A worker-initiated host request is not forwarded. It is answered on the
    /// spot, through `sinks.host_port` when the request has one and with
    /// [`HostRefusal::NotSupported`] otherwise, and the worker's next frame is
    /// read only after the reply is written. A host call is not forwarded
    /// either: its handler runs while the worker's output is still read (see
    /// [`host_call_exchange`]). Reading stays in this loop, so every wait is
    /// inside the request deadline and the cancellation select.
    pub(crate) async fn execute<T: Serialize + Sync + ?Sized>(
        &mut self,
        request_id: u64,
        payload: &T,
        trace: bool,
        deadline: tokio::time::Instant,
        mut cancelled: watch::Receiver<bool>,
        sinks: RequestSinks<'_>,
    ) -> Result<(), RuntimeError> {
        let RequestSinks {
            frames,
            control,
            host_port,
        } = sinks;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let request =
            WorkerInputFrame::request(request_id, self.identity, Some(remaining), payload);
        let request = if trace { request } else { request.untraced() };
        let exchange = async {
            let expected_trace_generation = {
                let mut pending = self.trace_state.lock().await;
                self.input
                    .start_request(request_id, self.identity, &request)
                    .await?;
                pending.take()
            };
            if let Some(control) = control {
                control
                    .send(WorkerRequestControl {
                        request_id,
                        identity: self.identity,
                        input: self.input.clone(),
                    })
                    .map_err(|_| RuntimeError::ControlReceiverClosed)?;
            }
            let mut sequence = ResponseSequence::new(request_id, self.identity);
            let mut read_during_call = VecDeque::new();
            while !sequence.is_reusable() {
                let frame = match read_during_call.pop_front() {
                    Some(frame) => frame,
                    None => read_response_frame(&mut self.stdout).await?,
                };
                sequence
                    .accept(&frame)
                    .map_err(RuntimeError::from_wire_protocol)?;

                // `accept` has matched a host request's or host call's request
                // and worker identity against this lease, so the port receives
                // the lease's own values and nothing the worker chose except
                // `call_id`, which is only echoed back, and what it asks for.
                if let WorkerResponseFrame::HostRequest {
                    call_id, request, ..
                } = &frame
                {
                    let decision = match host_port {
                        Some(port) => {
                            port.answer(request_id, self.identity, *request, deadline)
                                .await
                        }
                        None => HostDecision::Refused {
                            reason: HostRefusal::NotSupported,
                        },
                    };
                    let reply = encode_host_reply(request_id, self.identity, *call_id, decision)?;

                    self.input
                        .host_reply(request_id, self.identity, reply)
                        .await?;

                    continue;
                }

                if let WorkerResponseFrame::HostCall {
                    call_id,
                    name,
                    payload,
                    wait_ms,
                    ..
                } = frame
                {
                    let call = async {
                        match host_port {
                            Some(port) => {
                                let wait = Duration::from_millis(wait_ms);

                                port.call(request_id, &name, payload, wait, deadline).await
                            }
                            None => HostCallResult::failed(
                                HostCallFailure::UnknownCall,
                                "this host runs no host calls",
                            ),
                        }
                    };

                    read_during_call = host_call_exchange(
                        call,
                        &mut self.stdout,
                        &self.input,
                        HostCallReplyTo {
                            request_id,
                            identity: self.identity,
                            call_id,
                        },
                    )
                    .await?;

                    continue;
                }

                if let WorkerResponseFrame::TraceSelectionRefused {
                    request_id: refusal_request,
                    identity,
                    generation,
                    refusal,
                } = &frame
                {
                    validate_trace_refusal(
                        request_id,
                        self.identity,
                        *refusal_request,
                        *identity,
                        expected_trace_generation,
                        *generation,
                        refusal,
                    )?;
                    continue;
                }
                frames
                    .send(frame)
                    .await
                    .map_err(|_| RuntimeError::ResponseReceiverClosed)?;
            }
            Ok::<_, RuntimeError>(())
        };

        let result = tokio::select! {
            result = tokio::time::timeout_at(deadline, exchange) => {
                result.map_err(|_| RuntimeError::RequestTimeout).and_then(|result| result)
            }
            changed = cancelled.changed() => {
                let _ = changed;

                Err(RuntimeError::RequestCancelled)
            }
        };
        match result {
            Ok(()) => {
                let deactivated = tokio::time::timeout_at(
                    deadline,
                    self.input.deactivate(request_id, self.identity),
                )
                .await
                .map_err(|_| RuntimeError::RequestTimeout)
                .and_then(|result| result);
                match deactivated {
                    Ok(()) => Ok(()),
                    Err(operation) => match self.kill_and_reap().await {
                        // The response is already terminal. Retiring the exact
                        // child makes it safe to preserve that completed
                        // response even when input cleanup could not finish.
                        Ok(()) => Ok(()),
                        Err(cleanup) => Err(RuntimeError::Cleanup {
                            operation: Box::new(operation),
                            cleanup: Box::new(cleanup),
                        }),
                    },
                }
            }
            Err(operation) => match self.kill_and_reap().await {
                Ok(()) => Err(operation),
                Err(cleanup) => Err(RuntimeError::Cleanup {
                    operation: Box::new(operation),
                    cleanup: Box::new(cleanup),
                }),
            },
        }
    }

    /// Waits for this exact child to exit without polling.
    pub(crate) async fn wait(&mut self) -> Result<ExitStatus, RuntimeError> {
        let status = self.process_faults.wait(&mut self.child).await?;
        self.exited(status);

        Ok(status)
    }

    /// Records the first observed exit of this child.
    fn exited(&mut self, status: ExitStatus) {
        if self.live && status.code() == Some(PHP_HARD_MEMORY_LIMIT_EXIT) {
            tracing::warn!(
                target: "ripht::worker",
                event = "worker.hard_memory_limit",
                slot_id = self.identity.slot_id(),
                pid = self.identity.pid().get(),
                "worker exited with status 137, which PHP's hard memory limit \
                 (memory_hard_limit_percent) reports; it is replaced like any crashed worker",
            );
        }
        self.live = false;
    }

    /// Stops and reaps this exact child, escalating after the grace period.
    pub(crate) async fn stop(&mut self, grace: Duration) -> Result<ExitStatus, RuntimeError> {
        let (_deadline, receiver) = watch::channel(tokio::time::Instant::now() + grace);

        self.stop_until(receiver).await
    }

    /// Stops this exact child by one deadline that may only move earlier.
    pub(crate) async fn stop_until(
        &mut self,
        mut deadline: watch::Receiver<tokio::time::Instant>,
    ) -> Result<ExitStatus, RuntimeError> {
        if !self.live {
            self.close_input().await;

            return self
                .process_faults
                .wait(&mut self.child)
                .await
                .map_err(RuntimeError::from);
        }

        // Last call for the process tree. The worker is still running here, and
        // that is the only reason its children can still be named; every line
        // below this one moves it closer to the point where they cannot.
        self.read_descendants_before_teardown();

        // An elapsed deadline has nothing left to wait for, so the signal must
        // come before every unbounded await. `close_input` parks on the writer task,
        // which itself can be parked inside a frame write to a stdin the worker
        // has stopped reading; running it first would give an immediate stop an
        // unbounded prologue. Killing first is what makes the trailing
        // `close_input` bounded: the reaped child's stdin read end is closed, so
        // the parked write fails and the writer task returns. `kill_and_reap`
        // already orders it this way.
        //
        // The `try_wait` guard is the other half of that ordering: a caller that
        // retries after a failed reap must not signal a process that is already
        // gone, because a second signal is refused and would mask the reap
        // failure the retry exists to clear.
        if *deadline.borrow() <= tokio::time::Instant::now() {
            if self.process_faults.try_wait(&mut self.child)?.is_none() {
                self.process_faults.kill(&mut self.child).await?;
            }
            let status = self.process_faults.wait(&mut self.child).await?;
            self.exited(status);
            self.close_input().await;

            return Ok(status);
        }

        let input_closed = {
            let close = self.input.close();
            tokio::pin!(close);
            tokio::select! {
                () = &mut close => true,
                () = stop_deadline(&mut deadline) => false,
            }
        };
        if !input_closed {
            return self.force_stop_after_deadline().await;
        }

        let waited = {
            let wait = self.process_faults.wait(&mut self.child);
            tokio::pin!(wait);
            tokio::select! {
                status = &mut wait => Some(status),
                () = stop_deadline(&mut deadline) => None,
            }
        };
        match waited {
            Some(status) => {
                let status = status?;
                self.exited(status);
                self.join_input_owner().await;

                Ok(status)
            }
            None => self.force_stop_after_deadline().await,
        }
    }

    async fn force_stop_after_deadline(&mut self) -> Result<ExitStatus, RuntimeError> {
        if self.process_faults.try_wait(&mut self.child)?.is_none() {
            self.process_faults.kill(&mut self.child).await?;
        }
        let status = self.process_faults.wait(&mut self.child).await?;
        self.exited(status);
        self.close_input().await;

        Ok(status)
    }

    async fn kill_and_reap(&mut self) -> Result<(), RuntimeError> {
        if self.live {
            self.read_descendants_before_teardown();

            if let Some(status) = self.process_faults.try_wait(&mut self.child)? {
                self.exited(status);
                self.close_input().await;

                return Ok(());
            }

            self.process_faults.kill(&mut self.child).await?;
            let status = self.process_faults.wait(&mut self.child).await?;
            self.exited(status);
            self.close_input().await;
        }

        Ok(())
    }

    async fn close_input(&mut self) {
        self.input.close().await;

        self.join_input_owner().await;
    }

    async fn join_input_owner(&mut self) {
        if let Some(owner) = self.input_owner.take() {
            let _ = owner.await;
        }
    }
}

async fn stop_deadline(deadline: &mut watch::Receiver<tokio::time::Instant>) {
    loop {
        let at = *deadline.borrow_and_update();
        if at <= tokio::time::Instant::now() {
            return;
        }
        tokio::select! {
            () = tokio::time::sleep_until(at) => return,
            changed = deadline.changed() => {
                if changed.is_err() {
                    tokio::time::sleep_until(at).await;
                    return;
                }
            }
        }
    }
}

/// Serves an axum `Router` on `listener` (with `TCP_NODELAY` and [`Connection`]
/// metadata enabled for PHP) until `shutdown` resolves.
///
/// # Errors
///
/// Returns [`RuntimeError::Serve`] if the underlying axum HTTP server fails.
pub async fn serve_router(
    listener: TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError> {
    serve_tcp(listener, router, None, shutdown).await
}

pub(crate) async fn serve_tcp(
    listener: TcpListener,
    router: Router,
    write_timeout: Option<Duration>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError> {
    let listener = NoDelayTcpListener(listener);
    match write_timeout {
        Some(timeout) => {
            serve_on(
                WriteDeadlineListener::new(listener, timeout),
                router,
                shutdown,
            )
            .await
        }
        None => serve_on(listener, router, shutdown).await,
    }
}

pub(crate) async fn serve_with_acceptor(
    listener: TcpListener,
    router: Router,
    acceptor: crate::TransportAcceptor,
    write_timeout: Option<Duration>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError> {
    let listener = crate::listener::AcceptingListener::new(NoDelayTcpListener(listener), acceptor);
    match write_timeout {
        Some(timeout) => {
            serve_on(
                WriteDeadlineListener::new(listener, timeout),
                router,
                shutdown,
            )
            .await
        }
        None => serve_on(listener, router, shutdown).await,
    }
}

async fn serve_on<L>(
    listener: L,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError>
where
    L: Listener,
    L::Addr: std::fmt::Debug,
    for<'a> Connection: axum::extract::connect_info::Connected<axum::serve::IncomingStream<'a, L>>,
{
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<Connection>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .map_err(RuntimeError::Serve)
}

pub(crate) struct NoDelayTcpListener(TcpListener);

impl Listener for NoDelayTcpListener {
    type Io = TcpStream;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, address) = Listener::accept(&mut self.0).await;
            if stream.set_nodelay(true).is_ok() {
                return (stream, address);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

/// Concrete host runtime failure.
///
/// Additional variants may be added as lifecycle coverage expands. Downstream
/// matches must include a wildcard arm.
#[derive(Debug)]
#[non_exhaustive]
pub enum RuntimeError {
    /// Worker executable path is empty.
    MissingProgram,
    /// Worker executable path is not absolute.
    ProgramMustBeAbsolute,
    /// The executable path no longer refers to the pinned worker.
    WorkerExecutableChanged(PathBuf),
    /// Process or transport I/O failed.
    Io(std::io::Error),
    /// The host could not duplicate stdout for worker application output.
    WorkerApplicationStdout(std::io::Error),
    /// Framed protocol validation failed.
    Protocol(ProtocolError),
    /// PHP request-frame projection failed.
    RequestFrame(crate::RequestProjectionError),
    /// A host response adapter could not project a worker response.
    ResponseProjection(&'static str),
    /// The router's aggregate ordinary-response buffer budget is exhausted.
    ResponseBufferExhausted,
    /// Encoded worker request exceeds the transport frame limit.
    RequestPayloadTooLarge {
        /// Encoded request length.
        length: usize,
        /// Maximum accepted frame length.
        limit: usize,
    },
    /// Spawned process did not expose a PID.
    MissingPid,
    /// Spawned process did not expose piped stdin.
    MissingStdin,
    /// Spawned process did not expose piped stdout.
    MissingStdout,
    /// Worker handshake exceeded its deadline.
    StartupTimeout,
    /// Worker startup was cancelled before the server began accepting traffic.
    StartupInterrupted,
    /// Runtime profile metadata failed validation before worker startup.
    InvalidRuntimeProfile(Box<crate::RuntimeProfileError>),
    /// Worker reported a different static PHP runtime than requested.
    WorkerRuntimeMismatch {
        /// Runtime identity requested by the host.
        expected: Box<WorkerRuntimeIdentity>,
        /// Runtime identity reported by the worker.
        actual: Box<WorkerRuntimeIdentity>,
    },
    /// Worker reported a different engine-extension fingerprint than the
    /// command requires.
    ///
    /// Both strings are opaque and compared byte for byte; see
    /// [`WorkerCommand::extension_fingerprint`].
    ExtensionMismatch {
        /// Fingerprint the command requires.
        expected: String,
        /// Fingerprint the worker reported.
        actual: String,
    },
    /// The worker refused to start and sent its startup error in place of its
    /// handshake.
    WorkerStartupFailed(String),
    /// Request exchange exceeded its deadline.
    RequestTimeout,
    /// Request execution was cancelled by its caller or host shutdown.
    RequestCancelled,
    /// A lifecycle deadline cannot be represented by Tokio's monotonic clock.
    DeadlineOverflow(TimeoutPhase),
    /// The request response receiver was dropped before completion.
    ResponseReceiverClosed,
    /// The request control receiver was dropped before handoff.
    ControlReceiverClosed,
    /// The dedicated worker input owner is no longer available.
    InputWriterClosed,
    /// A new request was submitted before the prior input epoch completed.
    RequestControlActive,
    /// The request owning a cooperative control handle already completed.
    RequestControlInactive,
    /// The runtime supervisor is no longer available.
    SupervisorClosed,
    /// No worker generation can service admitted work.
    WorkerUnavailable,
    /// Worker stream ended before the required frame.
    UnexpectedEof,
    /// A worker template ended while its workers served, and they ended with
    /// it.
    WorkerTemplateLost,
    /// Axum server failed.
    Serve(std::io::Error),
    /// Worker pool construction policy failed.
    PoolBuild(PoolBuildError),
    /// Worker pool transition failed.
    Pool(PoolError),
    /// Bounded admission failed.
    Admission(AdmissionError),
    /// Shutdown control transition failed.
    Control(ControlError),
    /// No commands were supplied for automatic worker resolution.
    MissingCommands,
    /// Command cardinality cannot be represented by the worker protocol.
    TooManyCommands,
    /// Fixed worker count and supplied command count differ.
    ///
    /// [`HostRuntime::start`](crate::HostRuntime::start) requires the
    /// command count to equal the fixed worker count — one command per slot.
    WorkerCommandCount {
        /// Worker count required by validated configuration.
        expected: u32,
        /// Number of commands supplied to the runtime.
        actual: u32,
    },
    /// A configured slot has no command.
    MissingCommand(u32),
    /// A live slot has no exact child owner.
    MissingChild(u32),
    /// No idle worker is available for immediate dispatch.
    NoIdleWorker,
    /// No queued request is available for dispatch.
    NoQueuedRequest,
    /// Host request identifiers are exhausted.
    RequestIdExhausted,
    /// Trace-selection generations cannot advance without wrapping.
    TraceSelectionGenerationExhausted,
    /// One or more live workers did not confirm the desired trace selection.
    TraceSelectionDelivery {
        /// Desired generation retained while failed workers are replaced.
        generation: u64,
        /// Every live slot that did not confirm delivery.
        failed_slots: Vec<u32>,
    },
    /// Startup failed and one or more previously started children could not be reaped.
    StartupCleanup {
        /// Original slot startup failure.
        startup: Box<RuntimeError>,
        /// Exact cleanup failure.
        cleanup: Box<RuntimeError>,
    },
    /// An operation failed and exact child cleanup also failed.
    Cleanup {
        /// Original operation failure.
        operation: Box<RuntimeError>,
        /// Exact cleanup failure.
        cleanup: Box<RuntimeError>,
    },
    /// Exact child stop or reap failures keyed by slot.
    StopFailures(Vec<(u32, String)>),
    /// Failed-spawn cleanup operations that did not complete.
    SpawnCleanup(Vec<String>),
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "worker I/O failed: {error}"),
            Self::WorkerApplicationStdout(error) => {
                write!(
                    formatter,
                    "worker application stdout preparation failed: {error}"
                )
            }
            Self::WorkerExecutableChanged(path) => write!(
                formatter,
                "worker executable {} changed; restart the server",
                path.display()
            ),
            Self::MissingProgram => formatter.write_str("worker executable is required"),
            Self::ProgramMustBeAbsolute => {
                formatter.write_str("worker executable path must be absolute")
            }
            Self::Protocol(error) => write!(formatter, "worker protocol failed: {error}"),
            Self::RequestFrame(error) => write!(formatter, "PHP request mapping failed: {error}"),
            Self::ResponseProjection(message) => {
                write!(formatter, "PHP response mapping failed: {message}")
            }
            Self::ResponseBufferExhausted => {
                formatter.write_str("ordinary response buffer budget is exhausted")
            }
            Self::RequestPayloadTooLarge { length, limit } => write!(
                formatter,
                "encoded worker request length {length} exceeds limit {limit}"
            ),
            Self::MissingPid => formatter.write_str("spawned worker has no process identifier"),
            Self::MissingStdin => formatter.write_str("spawned worker has no stdin pipe"),
            Self::MissingStdout => formatter.write_str("spawned worker has no stdout pipe"),
            Self::StartupTimeout => formatter.write_str("worker startup timed out"),
            Self::StartupInterrupted => formatter.write_str("worker startup interrupted"),
            Self::InvalidRuntimeProfile(error) => {
                write!(formatter, "invalid PHP runtime profile: {error}")
            }
            Self::WorkerRuntimeMismatch { expected, actual } => write!(
                formatter,
                "worker runtime mismatch: {}",
                describe_runtime_mismatch(expected, actual)
            ),
            Self::ExtensionMismatch { expected, actual } => write!(
                formatter,
                "worker extension mismatch: expected {:?}, reported {:?}",
                shortened(expected),
                shortened(actual)
            ),
            Self::WorkerStartupFailed(error) => write!(
                formatter,
                "PHP worker failed to start: {}",
                cut(error, STARTUP_FAILURE_DISPLAY_LEN)
            ),
            Self::RequestTimeout => formatter.write_str("worker request timed out"),
            Self::RequestCancelled => formatter.write_str("worker request was cancelled"),
            Self::DeadlineOverflow(phase) => {
                write!(
                    formatter,
                    "{phase:?} deadline exceeds the monotonic clock range"
                )
            }
            Self::ResponseReceiverClosed => {
                formatter.write_str("worker response receiver closed before completion")
            }
            Self::ControlReceiverClosed => {
                formatter.write_str("worker control receiver closed before handoff")
            }
            Self::InputWriterClosed => formatter.write_str("worker input writer is closed"),
            Self::RequestControlActive => {
                formatter.write_str("worker input already has an active request")
            }
            Self::RequestControlInactive => {
                formatter.write_str("worker request control is no longer active")
            }
            Self::SupervisorClosed => formatter.write_str("worker supervisor is unavailable"),
            Self::WorkerUnavailable => formatter.write_str("no worker is available"),
            Self::UnexpectedEof => formatter.write_str("worker stream ended before completion"),
            Self::WorkerTemplateLost => {
                formatter.write_str("the worker template exited, and the workers it forked with it")
            }
            Self::Serve(error) => write!(formatter, "HTTP server failed: {error}"),
            Self::PoolBuild(error) => write!(formatter, "worker pool construction failed: {error}"),
            Self::Pool(error) => write!(formatter, "worker pool transition failed: {error}"),
            Self::Admission(error) => write!(formatter, "worker admission failed: {error}"),
            Self::Control(error) => write!(formatter, "worker control failed: {error}"),
            Self::MissingCommands => formatter.write_str("at least one worker command is required"),
            Self::TooManyCommands => {
                formatter.write_str("worker command count exceeds protocol capacity")
            }
            Self::WorkerCommandCount { expected, actual } => write!(
                formatter,
                "worker command count {actual} does not match configured count {expected}"
            ),
            Self::MissingCommand(slot) => write!(formatter, "worker slot {slot} has no command"),
            Self::MissingChild(slot) => write!(formatter, "worker slot {slot} has no live child"),
            Self::NoIdleWorker => formatter.write_str("no idle worker is available"),
            Self::NoQueuedRequest => formatter.write_str("no queued request is available"),
            Self::RequestIdExhausted => {
                formatter.write_str("host request identifiers are exhausted")
            }
            Self::TraceSelectionGenerationExhausted => {
                formatter.write_str("trace-selection generations are exhausted")
            }
            Self::TraceSelectionDelivery {
                generation,
                failed_slots,
            } => {
                write!(
                    formatter,
                    "trace-selection generation {generation} was not confirmed by worker slots \
                     {failed_slots:?}"
                )
            }
            Self::StartupCleanup { startup, cleanup } => write!(
                formatter,
                "worker startup failed ({startup}) and cleanup failed ({cleanup})"
            ),
            Self::Cleanup { operation, cleanup } => write!(
                formatter,
                "worker operation failed ({operation}) and cleanup failed ({cleanup})"
            ),
            Self::StopFailures(failures) => write!(
                formatter,
                "{} worker processes could not be stopped and reaped",
                failures.len()
            ),
            Self::SpawnCleanup(failures) => write!(
                formatter,
                "{} failed-spawn cleanup operations failed",
                failures.len()
            ),
        }
    }
}

async fn reap_failed_spawn(
    child: &mut WorkerProcess,
    process_faults: &ProcessFaults,
) -> Result<(), RuntimeError> {
    let mut failures = Vec::new();
    let exited = match process_faults.try_wait(child) {
        Ok(status) => status.is_some(),
        Err(error) => {
            failures.push(format!("status check failed: {error}"));
            false
        }
    };

    if !exited && let Err(error) = process_faults.kill(child).await {
        failures.push(format!("kill failed: {error}"));
    }

    if let Err(error) = process_faults.wait(child).await {
        failures.push(format!("wait failed: {error}"));
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(RuntimeError::SpawnCleanup(failures))
    }
}

/// Names the field that actually diverged in a runtime handshake mismatch.
///
/// `WorkerRuntimeIdentity` compares by fingerprint, PHP version, and extension
/// set together, so a worker can fail the handshake on a version or extension
/// difference while both fingerprints are byte-identical. Naming the diverging
/// field keeps those cases from reading as two identical values presented as a
/// mismatch.
fn describe_runtime_mismatch(
    expected: &WorkerRuntimeIdentity,
    actual: &WorkerRuntimeIdentity,
) -> String {
    if expected.fingerprint() != actual.fingerprint() {
        return format!(
            "expected fingerprint {}, reported {}",
            expected.fingerprint(),
            actual.fingerprint()
        );
    }
    if expected.php_version() != actual.php_version() {
        return format!(
            "fingerprint {} matches but PHP version differs: expected {}, reported {}",
            expected.fingerprint(),
            expected.php_version(),
            actual.php_version()
        );
    }
    format!(
        "fingerprint {} and PHP {} match but extensions differ: expected [{}], reported [{}]",
        expected.fingerprint(),
        expected.php_version(),
        expected.extensions().join(", "),
        actual.extensions().join(", ")
    )
}

fn validate_trace_refusal(
    expected_request: u64,
    expected_identity: WorkerIdentity,
    actual_request: u64,
    actual_identity: WorkerIdentity,
    expected_generation: Option<u64>,
    selection_generation: u64,
    refusal: &TraceSelectionRefusal,
) -> Result<(), RuntimeError> {
    if actual_request != expected_request {
        return Err(RuntimeError::from_wire_protocol(
            ProtocolError::RequestIdentity {
                expected: expected_request,
                actual: actual_request,
            },
        ));
    }

    if actual_identity != expected_identity {
        return Err(RuntimeError::from_wire_protocol(
            ProtocolError::WorkerIdentity {
                expected: expected_identity,
                actual: actual_identity,
            },
        ));
    }

    if expected_generation != Some(selection_generation) {
        return Err(RuntimeError::from_wire_protocol(
            ProtocolError::TraceSelectionGeneration {
                expected: expected_generation.unwrap_or_default(),
                actual: selection_generation,
            },
        ));
    }

    tracing::warn!(
        target: "ripht::trace",
        event = "trace.selection_refused",
        request_id = expected_request,
        slot_id = expected_identity.slot_id(),
        generation = expected_identity.generation().get(),
        pid = expected_identity.pid().get(),
        selection_generation,
        refusal = ?refusal,
    );

    Ok(())
}

impl std::error::Error for RuntimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) | Self::WorkerApplicationStdout(error) | Self::Serve(error) => {
                Some(error)
            }
            Self::Protocol(error) => Some(error),
            Self::RequestFrame(error) => Some(error),
            Self::InvalidRuntimeProfile(error) => Some(error),
            Self::PoolBuild(error) => Some(error),
            Self::Pool(error) => Some(error),
            Self::Admission(error) => Some(error),
            Self::Control(error) => Some(error),
            Self::StartupCleanup { startup, .. } => Some(startup),
            Self::Cleanup { operation, .. } => Some(operation),
            _ => None,
        }
    }
}

impl From<std::io::Error> for RuntimeError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl RuntimeError {
    pub(crate) fn from_wire_protocol(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

impl From<crate::RequestProjectionError> for RuntimeError {
    fn from(error: crate::RequestProjectionError) -> Self {
        Self::RequestFrame(error)
    }
}

impl From<PoolBuildError> for RuntimeError {
    fn from(error: PoolBuildError) -> Self {
        Self::PoolBuild(error)
    }
}

impl From<PoolError> for RuntimeError {
    fn from(error: PoolError) -> Self {
        Self::Pool(error)
    }
}

impl From<AdmissionError> for RuntimeError {
    fn from(error: AdmissionError) -> Self {
        Self::Admission(error)
    }
}

impl From<ControlError> for RuntimeError {
    fn from(error: ControlError) -> Self {
        Self::Control(error)
    }
}

/// Longest fingerprint, in characters, that a mismatch message prints.
const FINGERPRINT_DISPLAY_LEN: usize = 128;

/// Cuts `fingerprint` to [`FINGERPRINT_DISPLAY_LEN`] characters and marks the cut.
///
/// A worker chooses the fingerprint it reports, so the message bounds what it
/// prints. The error still holds the whole string.
fn shortened(fingerprint: &str) -> std::borrow::Cow<'_, str> {
    cut(fingerprint, FINGERPRINT_DISPLAY_LEN)
}

/// The most of a worker's startup failure an error prints, in characters.
const STARTUP_FAILURE_DISPLAY_LEN: usize = 1024;

/// Cuts `text` to `length` characters and marks the cut.
fn cut(text: &str, length: usize) -> std::borrow::Cow<'_, str> {
    match text.char_indices().nth(length) {
        Some((end, _)) => std::borrow::Cow::Owned(format!("{}...", &text[..end])),
        None => std::borrow::Cow::Borrowed(text),
    }
}

pub(crate) async fn write_frame_async<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), RuntimeError> {
    let bytes = encode_frame(value)?;

    write_encoded_frame(writer, &bytes).await
}

pub(crate) fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, RuntimeError> {
    encode_frame_with_limit(value, DEFAULT_FRAME_LIMIT).map_err(RuntimeError::from_wire_protocol)
}

/// Frames a worker may write while its native waits on a host call: one
/// trace-selection refusal and one trace, the most a request carries.
const MAX_FRAMES_DURING_CALL: usize = 2;

/// Where a host call's reply goes.
struct HostCallReplyTo {
    request_id: u64,
    identity: WorkerIdentity,
    call_id: u64,
}

/// Runs one host call while the worker's output is still read, and returns the
/// frames read meanwhile, in order, for the frame loop to handle.
///
/// The worker's native is parked on the reply, so a frame of its request that
/// arrives means PHP stopped waiting (its client closed, its wait or deadline
/// ran out). That frame ends the exchange and drops `call`, which aborts the
/// handler. A trace or trace-selection refusal is not that proof, so the read
/// continues past one; a request carries at most one of each
/// ([`ResponseSequence`]), so a third such frame ends the request as a protocol
/// error instead of growing the queue. When the handler answers first, the
/// reply is written and the read already in flight is finished, never
/// restarted: a read cut short after its length prefix would split a frame.
async fn host_call_exchange(
    call: impl Future<Output = HostCallResult>,
    stdout: &mut WorkerStdout,
    input: &WorkerInputWriter,
    reply_to: HostCallReplyTo,
) -> Result<VecDeque<WorkerResponseFrame>, RuntimeError> {
    let HostCallReplyTo {
        request_id,
        identity,
        call_id,
    } = reply_to;
    let mut read = VecDeque::new();

    tokio::pin!(call);

    loop {
        let next = read_response_frame(stdout);

        tokio::pin!(next);

        tokio::select! {
            biased;
            result = &mut call => {
                let reply = encode_host_call_reply(request_id, identity, call_id, result)?;

                input.host_reply(request_id, identity, reply).await?;
                read.push_back(next.await?);

                return Ok(read);
            }
            frame = &mut next => {
                let frame = frame?;
                let still_waiting = frame.request_id() == request_id
                    && frame.identity() == identity
                    && matches!(
                        frame,
                        WorkerResponseFrame::Trace { .. }
                            | WorkerResponseFrame::TraceSelectionRefused { .. }
                    );

                if !still_waiting {
                    read.push_back(frame);

                    return Ok(read);
                }

                if read.len() == MAX_FRAMES_DURING_CALL {
                    return Err(RuntimeError::from_wire_protocol(ProtocolError::FrameOrder {
                        expected: "host_call_reply",
                        actual: frame.kind(),
                    }));
                }

                read.push_back(frame);
            }
        }
    }
}

/// Encodes a host call reply, refusing one past [`HOST_CALL_FRAME_LIMIT`].
fn encode_host_call_reply(
    request_id: u64,
    identity: WorkerIdentity,
    call_id: u64,
    result: HostCallResult,
) -> Result<Vec<u8>, RuntimeError> {
    encode_frame_with_limit(
        &WorkerInputFrame::<()>::host_call_reply(request_id, identity, call_id, result),
        HOST_CALL_FRAME_LIMIT,
    )
    .map_err(RuntimeError::from_wire_protocol)
}

fn encode_host_reply(
    request_id: u64,
    identity: WorkerIdentity,
    call_id: u64,
    decision: HostDecision,
) -> Result<Vec<u8>, RuntimeError> {
    encode_frame_with_limit(
        &WorkerInputFrame::<()>::host_reply(request_id, identity, call_id, decision),
        HOST_REPLY_FRAME_LIMIT,
    )
    .map_err(RuntimeError::from_wire_protocol)
}

pub(crate) fn encode_trace_configuration(
    generation: u64,
    identity: WorkerIdentity,
    include: &[String],
    exclude: &[String],
    capture_types: bool,
) -> Result<Vec<u8>, RuntimeError> {
    encode_frame_with_limit(
        &WorkerInputFrame::<()>::Configure {
            generation,
            identity,
            include: include.to_vec(),
            exclude: exclude.to_vec(),
            capture_types,
        },
        TRACE_CONFIGURATION_FRAME_LIMIT,
    )
    .map_err(RuntimeError::from_wire_protocol)
}

async fn write_encoded_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
) -> Result<(), RuntimeError> {
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(bytes).await?;
    writer.flush().await?;

    Ok(())
}

/// Reads one worker response frame and applies the bound a host request or a
/// host call has.
///
/// Every frame is bounded by [`DEFAULT_FRAME_LIMIT`] while it is read, before
/// its kind is known. A host request carries only fixed-width fields, so one
/// longer than [`HOST_REQUEST_FRAME_LIMIT`] is refused with a typed
/// frame-too-large error before [`ResponseSequence::accept`] sees it, and a
/// host call longer than [`HOST_CALL_FRAME_LIMIT`] the same way.
async fn read_response_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<WorkerResponseFrame, RuntimeError> {
    let bytes = read_frame_bytes(reader).await?;
    let frame: WorkerResponseFrame = decode_frame(&bytes)?;
    let limit = match frame {
        WorkerResponseFrame::HostRequest { .. } => HOST_REQUEST_FRAME_LIMIT,
        WorkerResponseFrame::HostCall { .. } => HOST_CALL_FRAME_LIMIT,
        _ => DEFAULT_FRAME_LIMIT,
    };

    if bytes.len() > limit {
        return Err(RuntimeError::from_wire_protocol(
            ProtocolError::FrameTooLarge {
                length: bytes.len(),
                limit,
            },
        ));
    }

    Ok(frame)
}

pub(crate) async fn read_frame_bytes<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, RuntimeError> {
    let mut length = [0_u8; 4];
    reader
        .read_exact(&mut length)
        .await
        .map_err(|error| match error.kind() {
            // Linux ends a Unix socket whose peer closed with input unread
            // with a reset, once the frames the peer sent have been read.
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset => {
                RuntimeError::UnexpectedEof
            }
            _ => RuntimeError::Io(error),
        })?;
    let length = u32::from_be_bytes(length) as usize;

    if length > DEFAULT_FRAME_LIMIT {
        return Err(RuntimeError::from_wire_protocol(
            ProtocolError::FrameTooLarge {
                length,
                limit: DEFAULT_FRAME_LIMIT,
            },
        ));
    }

    let mut bytes = vec![0_u8; length];
    reader.read_exact(&mut bytes).await?;

    Ok(bytes)
}

/// Reads a worker's handshake, or the startup failure the `expected` worker
/// sent in its place.
async fn read_handshake<R: AsyncRead + Unpin>(
    reader: &mut R,
    expected: WorkerIdentity,
) -> Result<WorkerReady, RuntimeError> {
    let bytes = read_frame_bytes(reader).await?;
    if let Ok(failed) = serde_json::from_slice::<WorkerStartupFailed>(&bytes) {
        failed
            .validate(expected.slot_id(), expected.generation(), expected.pid())
            .map_err(RuntimeError::from_wire_protocol)?;
        return Err(RuntimeError::WorkerStartupFailed(failed.startup_failure));
    }

    decode_frame(&bytes)
}

pub(crate) fn decode_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, RuntimeError> {
    serde_json::from_slice(bytes)
        .map_err(ProtocolError::from)
        .map_err(RuntimeError::from_wire_protocol)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn read_required<R: AsyncRead + Unpin, T: DeserializeOwned>(
        reader: &mut R,
    ) -> Result<T, RuntimeError> {
        decode_frame(&read_frame_bytes(reader).await?)
    }

    const FD_CLOEXEC: std::ffi::c_int = 1;
    const F_GETFD: std::ffi::c_int = 1;

    unsafe extern "C" {
        fn fcntl(descriptor: std::ffi::c_int, command: std::ffi::c_int, ...) -> std::ffi::c_int;
    }

    #[test]
    fn worker_environment_bulk_operations_are_explicit_and_value_free() {
        let secret = "worker-debug-secret";
        let command = WorkerCommand::new(PathBuf::from("/bin/true"))
            .expect("command")
            .overlay_envs([("FIRST", "one"), ("SECRET", secret)])
            .replace_envs([("ONLY", "replacement")])
            .overlay_envs([("ADDED", "overlay")]);

        assert_eq!(command.environment().len(), 2);
        assert_eq!(
            command.environment().get(std::ffi::OsStr::new("ONLY")),
            Some(&OsString::from("replacement"))
        );
        assert_eq!(
            command.environment().get(std::ffi::OsStr::new("ADDED")),
            Some(&OsString::from("overlay"))
        );
        assert!(!format!("{command:?}").contains(secret));
        assert!(!format!("{command:?}").contains("replacement"));
    }

    #[test]
    fn function_tracing_uses_the_exact_private_bootstrap_token() {
        let command = WorkerCommand::new(PathBuf::from("/bin/true"))
            .expect("command")
            .function_tracing(true);
        assert_eq!(
            command
                .environment()
                .get(std::ffi::OsStr::new(ripht_php_protocol::WORKER_TRACE_ENV)),
            Some(&OsString::from(ripht_php_protocol::WORKER_TRACE_TOKEN))
        );

        let command = command.function_tracing(false);
        assert!(
            !command
                .environment()
                .contains_key(std::ffi::OsStr::new(ripht_php_protocol::WORKER_TRACE_ENV))
        );
    }

    fn descriptor_flags(descriptor: RawFd) -> std::ffi::c_int {
        // SAFETY: F_GETFD reads flags from `descriptor` without a variadic
        // argument. Callers pass a live owned descriptor.
        unsafe { fcntl(descriptor, F_GETFD) }
    }

    fn wait_for_readable(descriptor: RawFd, timeout: Duration) {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .expect("application stdout close deadline");

        loop {
            let now = std::time::Instant::now();
            assert!(now < deadline, "application stdout did not close");
            let timeout = i32::try_from((deadline - now).as_millis())
                .unwrap_or(i32::MAX)
                .max(1);
            let mut watched = libc::pollfd {
                fd: descriptor,
                events: libc::POLLIN,
                revents: 0,
            };

            // SAFETY: `watched` remains initialized and live for this one-entry
            // poll, and `descriptor` is borrowed from the live application socket.
            let ready = unsafe { libc::poll(&mut watched, 1, timeout) };
            if ready > 0 {
                return;
            }
            if ready == 0 {
                panic!("application stdout did not close");
            }

            let error = std::io::Error::last_os_error();
            assert_eq!(error.kind(), std::io::ErrorKind::Interrupted, "{error}");
        }
    }

    #[test]
    fn worker_application_stdout_duplicate_is_close_on_exec() {
        let output = tempfile::tempfile().expect("application stdout file");
        let prepared =
            WorkerApplicationStdout::duplicate(output.as_fd()).expect("stdout duplicate");
        let descriptor = prepared.descriptor.as_raw_fd();

        assert_ne!(descriptor, WORKER_APPLICATION_STDOUT_FD);
        assert_ne!(descriptor_flags(descriptor) & FD_CLOEXEC, 0);
    }

    #[tokio::test]
    async fn worker_application_stdout_survives_exec_without_replacing_protocol_stdout() {
        let (mut application, application_writer) =
            std::os::unix::net::UnixStream::pair().expect("application stdout pair");
        let prepared = WorkerApplicationStdout::duplicate(application_writer.as_fd())
            .expect("stdout duplicate");
        drop(application_writer);

        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!(
                "printf application >&{WORKER_APPLICATION_STDOUT_FD}; printf frame"
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut child = prepared.spawn(&mut command).expect("worker process");
        let mut protocol = Vec::new();
        child
            .stdout
            .take()
            .expect("protocol stdout")
            .read_to_end(&mut protocol)
            .await
            .expect("protocol bytes");
        assert!(child.wait().await.expect("worker exit").success());

        let mut application_bytes = Vec::new();
        std::io::Read::read_to_end(&mut application, &mut application_bytes)
            .expect("application bytes");

        assert_eq!(protocol, b"frame");
        assert_eq!(application_bytes, b"application");
    }

    #[tokio::test]
    async fn a_worker_inherits_only_its_stdio_and_application_stdout() {
        let (peer, stray) = crate::process::inheritance::test_support::stray_descriptor();
        let output = tempfile::tempfile().expect("application stdout file");
        let prepared =
            WorkerApplicationStdout::duplicate(output.as_fd()).expect("stdout duplicate");
        let mut command = Command::new("/bin/sleep");
        command
            .arg("5")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let _child = prepared.spawn(&mut command).expect("worker process");
        drop(stray);

        crate::process::inheritance::test_support::assert_stray_released(peer);
    }

    #[test]
    fn worker_application_stdout_failed_spawn_releases_parent_owner() {
        let (mut application, application_writer) =
            std::os::unix::net::UnixStream::pair().expect("application stdout pair");
        let prepared = WorkerApplicationStdout::duplicate(application_writer.as_fd())
            .expect("stdout duplicate");
        drop(application_writer);

        let mut command = Command::new("/ripht/missing-worker");

        let error = prepared.spawn(&mut command).expect_err("spawn must fail");
        wait_for_readable(application.as_raw_fd(), Duration::from_secs(2));
        let mut byte = [0_u8; 1];
        let application_read = std::io::Read::read(&mut application, &mut byte);

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(application_read.expect("application stdout closes"), 0);
    }

    #[test]
    fn worker_application_stdout_preparation_has_a_named_runtime_error() {
        let error = RuntimeError::WorkerApplicationStdout(std::io::Error::other("duplicate"));

        assert_eq!(
            error.to_string(),
            "worker application stdout preparation failed: duplicate"
        );
        assert_eq!(
            std::error::Error::source(&error).unwrap().to_string(),
            "duplicate"
        );
    }

    #[test]
    fn runtime_mismatch_names_the_field_that_diverged() {
        let identity = |fingerprint: &str, version: &str, extensions: &[&str]| {
            WorkerRuntimeIdentity::try_new(
                fingerprint,
                version,
                extensions.iter().map(|name| (*name).to_string()).collect(),
            )
            .expect("identity")
        };
        let base = identity("a".repeat(64).as_str(), "8.5.9", &["curl", "igbinary"]);

        let fingerprint_differs = describe_runtime_mismatch(
            &base,
            &identity("b".repeat(64).as_str(), "8.5.9", &["curl", "igbinary"]),
        );
        assert!(fingerprint_differs.contains("expected fingerprint"));

        // Identical fingerprints: only the version or the extension set differs.
        let version_differs = describe_runtime_mismatch(
            &base,
            &identity("a".repeat(64).as_str(), "8.5.7", &["curl", "igbinary"]),
        );
        assert!(version_differs.contains("PHP version differs"));
        assert!(version_differs.contains("8.5.7"));

        let extensions_differ = describe_runtime_mismatch(
            &base,
            &identity("a".repeat(64).as_str(), "8.5.9", &["curl"]),
        );
        assert!(extensions_differ.contains("extensions differ"));
        assert!(extensions_differ.contains("igbinary"));
    }

    #[test]
    fn trace_refusal_requires_the_current_selection_generation() {
        let identity = WorkerIdentity::new(
            2,
            NonZeroU64::new(3).expect("generation"),
            NonZeroU32::new(4).expect("pid"),
        );

        assert!(
            validate_trace_refusal(
                5,
                identity,
                5,
                identity,
                Some(7),
                7,
                &TraceSelectionRefusal::ObserverNotRegistered,
            )
            .is_ok()
        );
        assert!(matches!(
            validate_trace_refusal(
                5,
                identity,
                5,
                identity,
                Some(8),
                7,
                &TraceSelectionRefusal::ObserverNotRegistered,
            ),
            Err(RuntimeError::Protocol(
                ProtocolError::TraceSelectionGeneration {
                    expected: 8,
                    actual: 7,
                }
            ))
        ));
    }

    #[test]
    fn runtime_error_preserves_nested_sources() {
        let operation = RuntimeError::Io(std::io::Error::other("operation"));
        let cleanup = RuntimeError::Cleanup {
            operation: Box::new(operation),
            cleanup: Box::new(RuntimeError::UnexpectedEof),
        };

        assert_eq!(
            std::error::Error::source(&cleanup).unwrap().to_string(),
            "worker I/O failed: operation"
        );
    }

    #[tokio::test]
    async fn accepted_tcp_socket_has_nodelay_before_handoff() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("listener address");
        let mut listener = NoDelayTcpListener(listener);
        let client = tokio::spawn(TcpStream::connect(address));
        let (accepted, peer) = Listener::accept(&mut listener).await;

        assert_eq!(
            peer,
            client
                .await
                .expect("client task")
                .expect("client")
                .local_addr()
                .expect("client address")
        );
        assert!(accepted.nodelay().expect("TCP_NODELAY state"));
    }

    fn input_identity() -> WorkerIdentity {
        WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN)
    }

    fn input_process(
        delayed_read: bool,
    ) -> (
        Child,
        tokio::process::ChildStdout,
        WorkerInputWriter,
        tokio::task::JoinHandle<()>,
    ) {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(if delayed_read {
                "sleep 0.1; cat"
            } else {
                "cat"
            })
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("input process");
        let stdin = child.stdin.take().expect("input stdin");
        let stdout = child.stdout.take().expect("input stdout");
        let (input, owner) = WorkerInputWriter::spawn(stdin);

        (child, stdout, input, owner)
    }

    #[tokio::test]
    async fn queued_control_after_deactivation_emits_no_frame() {
        let (mut child, mut stdout, input, owner) = input_process(false);
        let identity = input_identity();
        let request = WorkerInputFrame::request(7, identity, None, vec![1_u8]);
        input
            .start_request(7, identity, &request)
            .await
            .expect("start request");
        let _: WorkerInputFrame<Vec<u8>> = read_required(&mut stdout).await.expect("request frame");
        let control = WorkerRequestControl {
            request_id: 7,
            identity,
            input: input.clone(),
        };
        let (entered, release) = input.pause().await.expect("pause input owner");
        entered.await.expect("input owner paused");
        let (result, response) = oneshot::channel();
        input
            .send(WorkerInputCommand::Deactivate {
                request_id: 7,
                identity,
                result,
            })
            .await
            .expect("queue deactivation");
        let queued_control =
            tokio::spawn(async move { control.send(WorkerControlAction::HostAbort).await });
        tokio::task::yield_now().await;
        release.send(()).expect("release input owner");

        response
            .await
            .expect("deactivation result")
            .expect("deactivate request");
        assert!(matches!(
            queued_control.await.expect("control task"),
            Err(RuntimeError::RequestControlInactive)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), stdout.read_u8())
                .await
                .is_err(),
            "inactive control emitted bytes"
        );

        let next = WorkerInputFrame::request(8, identity, None, vec![2_u8]);
        input
            .start_request(8, identity, &next)
            .await
            .expect("start next request");
        let decoded: WorkerInputFrame<Vec<u8>> = read_required(&mut stdout)
            .await
            .expect("next request frame");
        assert_eq!(decoded.request_id(), Some(8));
        input
            .deactivate(8, identity)
            .await
            .expect("deactivate next");
        input.close().await;
        owner.await.expect("input owner");
        child.wait().await.expect("input process exit");
    }

    #[tokio::test]
    async fn cancelled_request_send_finishes_frame_and_preserves_reuse() {
        let (mut child, mut stdout, input, owner) = input_process(true);
        let identity = input_identity();
        let request = WorkerInputFrame::request(7, identity, None, vec![u8::MAX; 1024 * 1024]);
        let request_input = input.clone();
        let send =
            tokio::spawn(async move { request_input.start_request(7, identity, &request).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        send.abort();
        assert!(send.await.expect_err("send task cancelled").is_cancelled());

        let decoded: WorkerInputFrame<Vec<u8>> = read_required(&mut stdout)
            .await
            .expect("complete request frame");
        assert_eq!(decoded.request_id(), Some(7));
        input
            .deactivate(7, identity)
            .await
            .expect("deactivate cancelled caller request");

        let next = WorkerInputFrame::request(8, identity, None, vec![2_u8]);
        input
            .start_request(8, identity, &next)
            .await
            .expect("start next request");
        let decoded: WorkerInputFrame<Vec<u8>> = read_required(&mut stdout)
            .await
            .expect("next request frame");
        assert_eq!(decoded.request_id(), Some(8));
        input
            .deactivate(8, identity)
            .await
            .expect("deactivate next");
        input.close().await;
        owner.await.expect("input owner");
        child.wait().await.expect("input process exit");
    }

    #[tokio::test]
    async fn cancelled_control_send_finishes_frame_and_preserves_reuse() {
        let (mut child, mut stdout, input, owner) = input_process(false);
        let identity = input_identity();
        let request = WorkerInputFrame::request(7, identity, None, vec![1_u8]);
        input
            .start_request(7, identity, &request)
            .await
            .expect("start request");
        let _: WorkerInputFrame<Vec<u8>> = read_required(&mut stdout).await.expect("request frame");
        let (entered, release) = input.pause().await.expect("pause input owner");
        entered.await.expect("input owner paused");
        let control = WorkerRequestControl {
            request_id: 7,
            identity,
            input: input.clone(),
        };
        let send =
            tokio::spawn(async move { control.send(WorkerControlAction::ClientClosed).await });

        while input.commands.capacity() == WORKER_INPUT_CAPACITY {
            tokio::task::yield_now().await;
        }

        send.abort();
        assert!(send.await.expect_err("send task cancelled").is_cancelled());
        release.send(()).expect("release input owner");

        let decoded: WorkerInputFrame<()> = read_required(&mut stdout)
            .await
            .expect("complete control frame");
        assert!(matches!(
            decoded,
            WorkerInputFrame::Control {
                request_id: 7,
                action: WorkerControlAction::ClientClosed,
                ..
            }
        ));
        input
            .deactivate(7, identity)
            .await
            .expect("deactivate request");

        let next = WorkerInputFrame::request(8, identity, None, vec![2_u8]);
        input
            .start_request(8, identity, &next)
            .await
            .expect("start next request");
        let decoded: WorkerInputFrame<Vec<u8>> = read_required(&mut stdout)
            .await
            .expect("next request frame");
        assert_eq!(decoded.request_id(), Some(8));
        input
            .deactivate(8, identity)
            .await
            .expect("deactivate next");
        input.close().await;
        owner.await.expect("input owner");
        child.wait().await.expect("input process exit");
    }

    fn framed(bytes: &[u8]) -> Vec<u8> {
        let mut frame = (bytes.len() as u32).to_be_bytes().to_vec();

        frame.extend_from_slice(bytes);

        frame
    }

    /// A host request frame padded with trailing JSON whitespace to `length`.
    fn host_request_bytes(length: usize) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(&WorkerResponseFrame::HostRequest {
            request_id: 7,
            identity: input_identity(),
            call_id: 1,
            request: ripht_php_protocol::HostRequestKind::Status,
        })
        .expect("host request JSON");

        assert!(bytes.len() <= length, "the frame itself fits the limit");
        bytes.resize(length, b' ');

        bytes
    }

    #[tokio::test]
    async fn a_host_request_frame_is_bounded_by_its_own_limit() {
        let at_limit = framed(&host_request_bytes(HOST_REQUEST_FRAME_LIMIT));
        let frame = read_response_frame(&mut at_limit.as_slice())
            .await
            .expect("a frame at the limit is read");

        assert!(matches!(frame, WorkerResponseFrame::HostRequest { .. }));

        let over_limit = framed(&host_request_bytes(HOST_REQUEST_FRAME_LIMIT + 1));

        assert!(matches!(
            read_response_frame(&mut over_limit.as_slice()).await,
            Err(RuntimeError::Protocol(ProtocolError::FrameTooLarge {
                length,
                limit: HOST_REQUEST_FRAME_LIMIT,
            })) if length == HOST_REQUEST_FRAME_LIMIT + 1
        ));
    }

    /// Linux resets the socket of a peer that exits with input unread, which
    /// is how a template that fails before reading its init frame ends.
    #[tokio::test]
    async fn a_peer_that_exits_with_input_unread_ends_the_stream_after_its_frames() {
        let (host, peer) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        std::io::Write::write_all(&mut &host, &framed(b"init")).expect("host frame");
        std::io::Write::write_all(&mut &peer, &framed(b"failed")).expect("peer frame");
        drop(peer);
        host.set_nonblocking(true).expect("nonblocking socket");
        let mut host = tokio::net::UnixStream::from_std(host).expect("tokio socket");

        assert_eq!(
            read_frame_bytes(&mut host).await.expect("the peer's frame"),
            b"failed"
        );
        assert!(matches!(
            read_frame_bytes(&mut host).await,
            Err(RuntimeError::UnexpectedEof)
        ));
    }

    #[tokio::test]
    async fn only_a_host_request_has_the_small_frame_bound() {
        let body = serde_json::to_vec(&WorkerResponseFrame::Body {
            request_id: 7,
            identity: input_identity(),
            bytes: vec![b'x'; 4 * HOST_REQUEST_FRAME_LIMIT],
        })
        .expect("body JSON");
        let body = framed(&body);

        assert!(matches!(
            read_response_frame(&mut body.as_slice()).await,
            Ok(WorkerResponseFrame::Body { .. })
        ));
    }

    /// The worker is a `tee` that repeats the frames the test writes onto its
    /// stdin as its own response, and keeps every byte the host writes after
    /// them in `sent`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_host_request_without_a_port_is_refused_as_not_supported() {
        let temp = tempfile::TempDir::new().expect("temporary directory");
        let sent = temp.path().join("sent");
        let mut process = Command::new("/bin/sh");

        process
            .arg("-c")
            .arg(r#"exec tee "$0""#)
            .arg(&sent)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = process.spawn().expect("scripted worker");
        let pid = child.id().and_then(NonZeroU32::new).expect("worker pid");
        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, pid);
        let request_id = 7;
        let mut script = Vec::new();

        for frame in [
            WorkerResponseFrame::HostRequest {
                request_id,
                identity,
                call_id: 1,
                request: ripht_php_protocol::HostRequestKind::Status,
            },
            WorkerResponseFrame::Head {
                request_id,
                identity,
                status: 200,
                headers: Vec::new(),
                shutdown: None,
            },
            WorkerResponseFrame::ResponseEnd {
                request_id,
                identity,
                shutdown: None,
            },
            WorkerResponseFrame::RequestDone {
                request_id,
                identity,
                report: ripht_php_protocol::WorkerExecutionReport::success(200),
                shutdown: None,
            },
        ] {
            ripht_php_protocol::write_frame(&mut script, &frame).expect("scripted frame");
        }

        child
            .stdin
            .as_mut()
            .expect("worker stdin")
            .write_all(&script)
            .await
            .expect("script written");

        let command = WorkerCommand::new(PathBuf::from("/bin/sh")).expect("absolute command");
        let mut worker =
            ChildWorker::from_test_child(child, 0, NonZeroU64::MIN, &command).expect("worker");
        let (frames, mut forwarded) = mpsc::channel(8);
        let (_cancel, cancelled) = watch::channel(false);

        worker
            .execute(
                request_id,
                &(),
                true,
                tokio::time::Instant::now() + Duration::from_secs(5),
                cancelled,
                RequestSinks {
                    frames,
                    control: None,
                    host_port: None,
                },
            )
            .await
            .expect("the request completes");
        worker
            .stop(Duration::from_secs(5))
            .await
            .expect("the worker stops");

        let mut kinds = Vec::new();

        while let Some(frame) = forwarded.recv().await {
            kinds.push(frame.kind());
        }

        assert_eq!(
            kinds,
            ["head", "response_end", "request_done"],
            "the host request is not forwarded"
        );

        let written = std::fs::read(&sent).expect("bytes the host wrote");
        let mut host_frames = &written[script.len()..];
        let mut replies = Vec::new();

        while let Some(frame) =
            ripht_php_protocol::read_frame::<WorkerInputFrame<serde_json::Value>>(&mut host_frames)
                .expect("a frame the host wrote")
        {
            if let WorkerInputFrame::HostReply {
                call_id, decision, ..
            } = frame
            {
                replies.push((call_id, decision));
            }
        }

        assert_eq!(
            replies,
            [(
                1,
                HostDecision::Refused {
                    reason: HostRefusal::NotSupported
                }
            )]
        );
    }

    #[test]
    fn the_largest_host_reply_fits_its_frame_limit() {
        let mut workers = ripht_php_protocol::HostWorkerCounts::default();
        workers.starting = u32::MAX;
        workers.idle = u32::MAX;
        workers.leased = u32::MAX;
        workers.draining = u32::MAX;
        workers.stopping = u32::MAX;
        workers.unavailable = u32::MAX;
        workers.dead = u32::MAX;
        let maximum = HostDecision::Status(ripht_php_protocol::HostStatusFacts {
            phase: ripht_php_protocol::HostPhase::Cancelling,
            admits_work: false,
            queued: u32::MAX,
            workers,
            background_failures: u32::MAX,
        });
        let bytes = encode_host_reply(
            u64::MAX,
            WorkerIdentity::new(u32::MAX, NonZeroU64::MAX, NonZeroU32::MAX),
            u64::MAX,
            maximum,
        )
        .expect("the largest reply fits");

        assert!(bytes.len() <= HOST_REPLY_FRAME_LIMIT);
    }

    #[tokio::test]
    async fn a_host_reply_reaches_only_the_active_request() {
        let (mut child, mut stdout, input, owner) = input_process(false);
        let identity = input_identity();
        let request = WorkerInputFrame::request(7, identity, None, vec![1_u8]);

        input
            .start_request(7, identity, &request)
            .await
            .expect("start request");
        let _: WorkerInputFrame<Vec<u8>> = read_required(&mut stdout).await.expect("request frame");

        input
            .host_reply(
                7,
                identity,
                encode_host_reply(7, identity, 3, HostDecision::Accepted).expect("encoded reply"),
            )
            .await
            .expect("reply to the active request");

        let reply: WorkerInputFrame<()> = read_required(&mut stdout).await.expect("reply frame");

        assert!(matches!(
            reply,
            WorkerInputFrame::HostReply {
                request_id: 7,
                call_id: 3,
                decision: HostDecision::Accepted,
                ..
            }
        ));

        let stale =
            WorkerIdentity::new(0, NonZeroU64::new(2).expect("generation"), NonZeroU32::MIN);

        assert!(matches!(
            input
                .host_reply(
                    8,
                    identity,
                    encode_host_reply(8, identity, 4, HostDecision::Accepted)
                        .expect("encoded reply")
                )
                .await,
            Err(RuntimeError::RequestControlInactive)
        ));
        assert!(matches!(
            input
                .host_reply(
                    7,
                    stale,
                    encode_host_reply(7, stale, 4, HostDecision::Accepted).expect("encoded reply")
                )
                .await,
            Err(RuntimeError::RequestControlInactive)
        ));

        input
            .deactivate(7, identity)
            .await
            .expect("deactivate request");

        assert!(matches!(
            input
                .host_reply(
                    7,
                    identity,
                    encode_host_reply(7, identity, 4, HostDecision::Accepted)
                        .expect("encoded reply")
                )
                .await,
            Err(RuntimeError::RequestControlInactive)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), stdout.read_u8())
                .await
                .is_err(),
            "a refused reply emitted bytes"
        );

        input.close().await;
        owner.await.expect("input owner");
        child.wait().await.expect("input process exit");
    }

    #[tokio::test]
    async fn spawn_failure_returns_exact_live_child_without_inline_cleanup() {
        let faults = ProcessFaultControl::default();
        faults.fail_persistently(false, true, true);
        let command = WorkerCommand::new(PathBuf::from("/bin/sleep"))
            .expect("absolute command")
            .arg("30")
            .with_process_fault_control(&faults);

        let started = tokio::time::Instant::now();
        let failure =
            match ChildWorker::spawn(&command, 0, NonZeroU64::MIN, (), Duration::from_millis(20))
                .await
            {
                Ok(_) => panic!("sleep never emits a worker handshake"),
                Err(failure) => failure,
            };
        assert!(started.elapsed() < Duration::from_millis(250));
        let (error, retained) = failure.into_parts();
        assert!(matches!(error, RuntimeError::StartupTimeout));
        let mut retained = retained.expect("supervisor receives exact child ownership");
        assert!(retained.identity().is_some());
        assert!(retained.is_live());
        assert!(matches!(
            retained.stop().await,
            Err(RuntimeError::SpawnCleanup(_))
        ));
        assert!(retained.is_live());

        faults.release();
        retained.stop().await.expect("released cleanup reaps child");
        assert!(!retained.is_live());
    }

    #[tokio::test]
    async fn failed_spawn_cleanup_failure_retains_child_for_exact_retry() {
        let command = WorkerCommand::new(PathBuf::from("/bin/sleep"))
            .expect("absolute command")
            .arg("30")
            .with_process_failures(0, 1, 1);
        let mut process = Command::new(&command.program);
        process
            .args(&command.args)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = process.spawn().expect("sleep process");
        let mut retained = FailedSpawnChild {
            identity: child
                .id()
                .and_then(NonZeroU32::new)
                .map(|pid| WorkerIdentity::new(0, NonZeroU64::MIN, pid)),
            child: WorkerProcess::Exec(child),
            live: true,
            process_faults: command.process_faults.clone(),
            descendants: WorkerDescendants::default(),
        };

        assert!(matches!(
            retained.stop().await,
            Err(RuntimeError::SpawnCleanup(_))
        ));
        assert!(retained.is_live());
        retained.stop().await.expect("retry reaps exact child");
        assert!(!retained.is_live());
    }

    /// Long enough that only a genuinely stuck stop trips it.
    const STOP_ORDERING_TIMEOUT: Duration = Duration::from_secs(5);

    /// Builds a live child whose input writer task is parked, so `close_input`
    /// cannot complete until the returned sender releases it.
    async fn parked_input_worker(
        faults: &ProcessFaultControl,
    ) -> (ChildWorker, oneshot::Sender<()>) {
        let mut process = Command::new("/bin/sleep");
        process
            .arg("30")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = process.spawn().expect("sleep process");
        let stdin = child.stdin.take().expect("worker stdin");
        let stdout = child.stdout.take().expect("worker stdout");
        let (input, input_owner) = WorkerInputWriter::spawn(stdin);
        let (entered, release) = input.pause().await.expect("park input writer");
        entered.await.expect("input writer parked");
        let pid = child.id().and_then(NonZeroU32::new).expect("worker pid");

        (
            ChildWorker {
                identity: WorkerIdentity::new(0, NonZeroU64::MIN, pid),
                child: WorkerProcess::Exec(child),
                input,
                input_owner: Some(input_owner),
                stdout: Box::new(stdout),
                live: true,
                process_faults: faults.0.clone(),
                descendants: WorkerDescendants::default(),
                trace_state: Arc::new(Mutex::new(None)),
            },
            release,
        )
    }

    #[tokio::test]
    async fn zero_grace_stop_kills_before_awaiting_the_parked_input_writer() {
        let faults = ProcessFaultControl::default();
        let (mut worker, release) = parked_input_worker(&faults).await;
        let kill_block = faults.block_next_kill();
        let stop = tokio::spawn(async move { worker.stop(Duration::ZERO).await });

        tokio::time::timeout(STOP_ORDERING_TIMEOUT, kill_block.wait_until_blocked())
            .await
            .expect("zero-grace stop must signal before it awaits the input writer");

        kill_block.release();
        release.send(()).expect("release input writer");
        tokio::time::timeout(STOP_ORDERING_TIMEOUT, stop)
            .await
            .expect("zero-grace stop completes")
            .expect("stop task")
            .expect("zero-grace stop reaps the exact child");
    }

    #[tokio::test]
    async fn graceful_stop_deadline_includes_a_parked_input_writer() {
        let faults = ProcessFaultControl::default();
        let (mut worker, release) = parked_input_worker(&faults).await;
        let kill_block = faults.block_next_kill();
        let grace = Duration::from_millis(50);
        let stop = tokio::spawn(async move { worker.stop(grace).await });

        tokio::time::timeout(STOP_ORDERING_TIMEOUT, kill_block.wait_until_blocked())
            .await
            .expect("the same graceful deadline interrupts input closure");
        kill_block.release();
        release.send(()).expect("release input writer");
        tokio::time::timeout(STOP_ORDERING_TIMEOUT, stop)
            .await
            .expect("graceful stop completes")
            .expect("stop task")
            .expect("graceful stop reaps the exact child");
    }

    /// How long a poll may wait on something the operating system does
    /// asynchronously: a shell reaching its fork, or a killed process leaving
    /// the table. Every wait here is a fixed number of short sleeps rather than
    /// a deadline, so a hung fixture fails the test instead of the suite.
    const PROCESS_POLL_ATTEMPTS: usize = 40;
    const PROCESS_POLL_DELAY: Duration = Duration::from_millis(50);

    /// Builds a live worker that forks a grandchild and never reaps it.
    ///
    /// This is the shape the direct-child teardown misses: the shell does not
    /// `exec`, so the `sleep` is a second process that reparents to init the
    /// moment the shell dies.
    fn forking_worker() -> ChildWorker {
        let mut process = Command::new("/bin/sh");
        process
            .arg("-c")
            .arg("sleep 30 & wait")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = process.spawn().expect("forking shell");
        let stdin = child.stdin.take().expect("worker stdin");
        let stdout = child.stdout.take().expect("worker stdout");
        let (input, input_owner) = WorkerInputWriter::spawn(stdin);
        let pid = child.id().and_then(NonZeroU32::new).expect("worker pid");

        ChildWorker {
            identity: WorkerIdentity::new(0, NonZeroU64::MIN, pid),
            child: WorkerProcess::Exec(child),
            input,
            input_owner: Some(input_owner),
            stdout: Box::new(stdout),
            live: true,
            process_faults: ProcessFaults::default(),
            descendants: WorkerDescendants::default(),
            trace_state: Arc::new(Mutex::new(None)),
        }
    }

    fn retained_descendant(worker: &ChildWorker) -> Option<crate::process::ProcessIdentity> {
        worker
            .descendants
            .topology
            .as_ref()?
            .matching()
            .expect("revalidate retained members")
            .into_iter()
            .find(|member| member.pid() != worker.identity.pid())
    }

    /// Reads the worker's tree until the fork it started shows up.
    async fn awaited_descendant(worker: &mut ChildWorker) -> crate::process::ProcessIdentity {
        for _ in 0..PROCESS_POLL_ATTEMPTS {
            worker.read_descendants().await;
            if let Some(descendant) = retained_descendant(worker) {
                return descendant;
            }
            tokio::time::sleep(PROCESS_POLL_DELAY).await;
        }

        panic!("the forking worker never produced an observable descendant");
    }

    async fn assert_descendant_is_gone(descendant: crate::process::ProcessIdentity) {
        for _ in 0..PROCESS_POLL_ATTEMPTS {
            if !descendant
                .is_current()
                .expect("revalidate descendant identity")
            {
                return;
            }
            tokio::time::sleep(PROCESS_POLL_DELAY).await;
        }

        panic!("descendant {descendant} outlived the worker that started it");
    }

    #[tokio::test]
    async fn a_fork_taken_after_worker_start_joins_the_retained_set() {
        let mut worker = forking_worker();
        let descendant = awaited_descendant(&mut worker).await;

        assert_ne!(descendant.pid(), worker.identity.pid());
        assert!(
            worker
                .descendants
                .topology
                .as_ref()
                .expect("retained topology")
                .contains_captured(descendant.pid().get())
        );

        // A read taken once the root is gone must not forget what was read
        // while it was alive. That is the whole ordering contract: the set is
        // built ahead of teardown precisely because it cannot be rebuilt after
        // one, and a read that races the worker's death must degrade to a
        // no-op rather than to an empty set.
        worker
            .stop(Duration::ZERO)
            .await
            .expect("forced stop reaps the worker");
        worker.read_descendants().await;

        assert!(
            worker
                .descendants
                .topology
                .as_ref()
                .expect("retained topology")
                .contains_captured(descendant.pid().get())
        );

        drop(worker);
        assert_descendant_is_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_graceful_stop_reaps_the_fork_the_worker_left() {
        let mut worker = forking_worker();
        let descendant = awaited_descendant(&mut worker).await;

        worker
            .stop(Duration::from_millis(50))
            .await
            .expect("graceful stop reaps the worker");
        drop(worker);

        assert_descendant_is_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_forced_stop_reaps_the_fork_the_worker_left() {
        let mut worker = forking_worker();
        let descendant = awaited_descendant(&mut worker).await;

        worker
            .stop(Duration::ZERO)
            .await
            .expect("forced stop reaps the worker");
        drop(worker);

        assert_descendant_is_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_worker_that_dies_unasked_leaves_no_fork_behind() {
        let mut worker = forking_worker();
        let descendant = awaited_descendant(&mut worker).await;

        // Nothing asks this worker to stop, so no teardown read runs and the
        // reap has only what was read while the worker was serving.
        let WorkerProcess::Exec(child) = &mut worker.child else {
            unreachable!("the forking shell is executed");
        };
        child.start_kill().expect("crash the worker");
        worker.wait().await.expect("observe the worker exit");
        drop(worker);

        assert_descendant_is_gone(descendant).await;
    }

    #[tokio::test]
    async fn a_live_workers_tree_is_read_at_most_once_per_interval() {
        let mut worker = forking_worker();

        assert!(
            worker.is_descendant_read_due(),
            "a worker whose tree was never read is due immediately"
        );
        worker.read_descendants().await;
        assert!(
            !worker.is_descendant_read_due(),
            "a just-read tree must not cost a second census on the next request"
        );

        worker
            .stop(Duration::ZERO)
            .await
            .expect("forced stop reaps the worker");
        assert!(
            !worker.is_descendant_read_due(),
            "a dead worker is never worth another census"
        );
    }

    fn startup_failure(pid: u32, startup_failure: String) -> Vec<u8> {
        let mut frame = Vec::new();
        ripht_php_protocol::write_frame(
            &mut frame,
            &WorkerStartupFailed {
                protocol: ripht_php_protocol::PROTOCOL_VERSION,
                identity: WorkerIdentity::new(
                    0,
                    NonZeroU64::MIN,
                    NonZeroU32::new(pid).expect("pid"),
                ),
                startup_failure,
            },
        )
        .expect("startup failure frame");
        frame
    }

    #[tokio::test]
    async fn a_startup_failure_sent_for_the_handshake_names_the_worker_error() {
        let expected = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(42).expect("pid"));
        let frame = startup_failure(
            42,
            "PHP does not know the INI directive \"memory_limt\"".into(),
        );

        let error = read_handshake(&mut frame.as_slice(), expected)
            .await
            .expect_err("a startup failure is not a handshake");

        assert!(
            matches!(&error, RuntimeError::WorkerStartupFailed(text) if text.contains("memory_limt")),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "PHP worker failed to start: PHP does not know the INI directive \"memory_limt\""
        );
    }

    #[tokio::test]
    async fn a_startup_failure_from_another_process_is_a_protocol_error() {
        let expected = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(42).expect("pid"));
        let frame = startup_failure(7, "refused".into());

        let error = read_handshake(&mut frame.as_slice(), expected)
            .await
            .expect_err("another process's failure");

        assert!(
            matches!(
                error,
                RuntimeError::Protocol(ProtocolError::WorkerIdentity { .. })
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_long_startup_failure_prints_bounded_and_keeps_the_whole_text() {
        let text = "x".repeat(STARTUP_FAILURE_DISPLAY_LEN + 10);
        let error = RuntimeError::WorkerStartupFailed(text.clone());

        assert_eq!(
            error.to_string(),
            format!(
                "PHP worker failed to start: {}...",
                "x".repeat(STARTUP_FAILURE_DISPLAY_LEN)
            )
        );
        assert!(matches!(&error, RuntimeError::WorkerStartupFailed(kept) if *kept == text));
    }

    #[test]
    fn an_extension_mismatch_prints_a_bounded_fingerprint_and_keeps_the_whole_one() {
        let reported = "x".repeat(4096);
        let error = RuntimeError::ExtensionMismatch {
            expected: "hello@1.0.0".to_string(),
            actual: reported.clone(),
        };
        let text = error.to_string();

        assert_eq!(
            text,
            format!(
                "worker extension mismatch: expected \"hello@1.0.0\", reported \"{}...\"",
                "x".repeat(FINGERPRINT_DISPLAY_LEN)
            )
        );
        assert!(
            matches!(&error, RuntimeError::ExtensionMismatch { actual, .. } if *actual == reported),
            "the error still holds the string the worker reported"
        );
    }

    #[test]
    fn a_fingerprint_at_the_display_length_is_printed_whole() {
        let at_length = "y".repeat(FINGERPRINT_DISPLAY_LEN);

        assert_eq!(shortened(&at_length), at_length);
        assert_eq!(
            shortened(&format!("{at_length}z")),
            format!("{at_length}...")
        );
    }

    #[test]
    fn shortening_never_splits_a_multibyte_character() {
        let wide = "é".repeat(FINGERPRINT_DISPLAY_LEN + 1);

        assert_eq!(
            shortened(&wide),
            format!("{}...", "é".repeat(FINGERPRINT_DISPLAY_LEN))
        );
    }
}
