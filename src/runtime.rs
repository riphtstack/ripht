use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::Router;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
#[cfg(test)]
use tokio::sync::Semaphore;
use tokio::sync::{mpsc, watch};

use crate::TimeoutPhase;
use crate::http::AcceptedSocketFacts;
use crate::protocol::{
    DEFAULT_FRAME_LIMIT, ProtocolError, WorkerIdentity, WorkerInit, WorkerReady, WorkerRequest,
    WorkerResponseFrame,
};
use crate::worker::ResponseSequence;
use crate::{AdmissionError, ControlError, PoolBuildError, PoolError};

/// Concrete command used to spawn an application worker.
#[derive(Clone)]
pub struct WorkerCommand {
    /// Worker executable.
    program: PathBuf,
    /// Worker-mode command arguments.
    args: Vec<String>,
    /// Explicit environment passed to the worker.
    env: BTreeMap<String, String>,
    /// Optional application working directory.
    current_dir: Option<PathBuf>,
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
    kill_block: Arc<ProcessBlock>,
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

    fn drain(semaphore: &Semaphore) {
        while let Ok(permit) = semaphore.try_acquire() {
            permit.forget();
        }
    }
}

impl ProcessFaults {
    #[cfg(test)]
    fn consume(counter: &AtomicUsize) -> bool {
        counter
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                if remaining == usize::MAX {
                    Some(usize::MAX)
                } else {
                    remaining.checked_sub(1)
                }
            })
            .is_ok()
    }

    fn try_wait(&self, child: &mut Child) -> std::io::Result<Option<ExitStatus>> {
        #[cfg(test)]
        if Self::consume(&self.try_wait) {
            return Err(injected_process_error("try_wait"));
        }
        child.try_wait()
    }

    async fn kill(&self, child: &mut Child) -> std::io::Result<()> {
        #[cfg(test)]
        self.kill_block.enter_if_enabled().await;
        #[cfg(test)]
        if Self::consume(&self.kill) {
            return Err(injected_process_error("kill"));
        }
        child.kill().await
    }

    async fn wait(&self, child: &mut Child) -> std::io::Result<ExitStatus> {
        #[cfg(test)]
        if Self::consume(&self.wait) {
            return Err(injected_process_error("wait"));
        }
        child.wait().await
    }
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct ProcessFaultControl(ProcessFaults);

#[cfg(test)]
pub(crate) struct ProcessKillBlockGuard {
    block: Arc<ProcessBlock>,
    released: bool,
}

#[cfg(test)]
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

#[cfg(test)]
impl Drop for ProcessKillBlockGuard {
    fn drop(&mut self) {
        self.release_once();
    }
}

#[cfg(test)]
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
    pub fn new(program: PathBuf) -> Result<Self, RuntimeError> {
        if program.as_os_str().is_empty() {
            return Err(RuntimeError::MissingProgram);
        }

        if !program.is_absolute() {
            return Err(RuntimeError::ProgramMustBeAbsolute);
        }

        Ok(Self {
            program,
            args: Vec::new(),
            env: BTreeMap::new(),
            current_dir: None,
            process_faults: ProcessFaults::default(),
        })
    }

    /// Appends one worker-mode argument.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Adds one explicit worker environment value.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }

    /// Sets the worker application directory.
    pub fn current_dir(mut self, path: PathBuf) -> Self {
        self.current_dir = Some(path);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_process_failures(self, try_wait: usize, kill: usize, wait: usize) -> Self {
        self.process_faults
            .try_wait
            .store(try_wait, Ordering::SeqCst);
        self.process_faults.kill.store(kill, Ordering::SeqCst);
        self.process_faults.wait.store(wait, Ordering::SeqCst);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_process_fault_control(mut self, control: &ProcessFaultControl) -> Self {
        self.process_faults = control.0.clone();
        self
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
            .finish()
    }
}

/// Exact supervised child process and framed transport.
pub(crate) struct ChildWorker {
    identity: WorkerIdentity,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    live: bool,
    process_faults: ProcessFaults,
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
    child: Child,
    live: bool,
    process_faults: ProcessFaults,
}

impl FailedSpawnChild {
    pub(crate) fn identity(&self) -> Option<WorkerIdentity> {
        self.identity
    }

    pub(crate) fn is_live(&self) -> bool {
        self.live
    }

    pub(crate) async fn stop(&mut self) -> Result<(), RuntimeError> {
        reap_failed_spawn(&mut self.child, &self.process_faults).await?;
        self.live = false;

        Ok(())
    }
}

impl ChildWorker {
    #[cfg(test)]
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

        Ok(Self {
            identity: WorkerIdentity::new(slot_id, generation, pid),
            child,
            stdin: Some(stdin),
            stdout,
            live: true,
            process_faults: command.process_faults.clone(),
        })
    }

    /// Spawns and validates one exact worker generation handshake.
    pub(crate) async fn spawn<T: Serialize>(
        command: &WorkerCommand,
        slot_id: u32,
        generation: NonZeroU64,
        payload: T,
        timeout: Duration,
    ) -> Result<Self, SpawnFailure> {
        let deadline = crate::lifecycle::tokio_deadline_after(tokio::time::Instant::now(), timeout)
            .map_err(|_| SpawnFailure {
                error: RuntimeError::DeadlineOverflow(TimeoutPhase::Startup),
                retained: None,
            })?;
        let mut process = Command::new(&command.program);
        process
            .args(&command.args)
            .env_clear()
            .envs(&command.env)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        if let Some(current_dir) = command.current_dir.as_ref() {
            process.current_dir(current_dir);
        }

        let mut child = process.spawn().map_err(|error| SpawnFailure {
            error: RuntimeError::from(error),
            retained: None,
        })?;
        let expected_identity = child
            .id()
            .and_then(NonZeroU32::new)
            .map(|pid| WorkerIdentity::new(slot_id, generation, pid));
        let setup = async {
            let identity = expected_identity.ok_or(RuntimeError::MissingPid)?;
            let mut stdin = child.stdin.take().ok_or(RuntimeError::MissingStdin)?;
            let mut stdout = child.stdout.take().ok_or(RuntimeError::MissingStdout)?;

            write_frame_async(&mut stdin, &WorkerInit::new(slot_id, generation, payload)).await?;
            let ready: WorkerReady = read_required(&mut stdout).await?;
            let identity = ready.validate(slot_id, generation, identity.pid())?;

            Ok::<_, RuntimeError>((identity, stdin, stdout))
        };
        let setup = tokio::time::timeout_at(deadline, setup)
            .await
            .map_err(|_| RuntimeError::StartupTimeout)
            .and_then(|result| result);
        let (identity, stdin, stdout) = match setup {
            Ok(parts) => parts,
            Err(error) => {
                return Err(SpawnFailure {
                    error,
                    retained: Some(FailedSpawnChild {
                        identity: expected_identity,
                        child,
                        live: true,
                        process_faults: command.process_faults.clone(),
                    }),
                });
            }
        };

        Ok(Self {
            identity,
            child,
            stdin: Some(stdin),
            stdout,
            live: true,
            process_faults: command.process_faults.clone(),
        })
    }

    /// Returns the exact live child identity.
    pub(crate) fn identity(&self) -> WorkerIdentity {
        self.identity
    }

    /// Reports whether this exact child still requires termination or reaping.
    pub(crate) fn is_live(&self) -> bool {
        self.live
    }

    /// Executes one request and forwards each validated frame to the caller.
    pub(crate) async fn execute<T: Serialize + Sync + ?Sized>(
        &mut self,
        request_id: u64,
        payload: &T,
        deadline: tokio::time::Instant,
        mut cancelled: watch::Receiver<bool>,
        frames: mpsc::Sender<WorkerResponseFrame>,
    ) -> Result<(), RuntimeError> {
        let request = WorkerRequest {
            request_id,
            identity: self.identity,
            payload,
        };

        let exchange = async {
            let stdin = self.stdin.as_mut().ok_or(RuntimeError::MissingStdin)?;
            write_frame_async(stdin, &request).await?;
            let mut sequence = ResponseSequence::new(request_id, self.identity);
            while !sequence.is_reusable() {
                let frame = read_required(&mut self.stdout).await?;
                sequence.accept(&frame)?;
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
            Ok(()) => Ok(()),
            Err(operation) => match self.kill_and_reap().await {
                Ok(()) => Err(operation),
                Err(cleanup) => Err(RuntimeError::Cleanup {
                    operation: Box::new(operation),
                    cleanup: Box::new(cleanup),
                }),
            },
        }
    }

    /// Observes process exit without waiting or changing process identity.
    pub(crate) fn try_wait(&mut self) -> Result<Option<ExitStatus>, RuntimeError> {
        let status = self.process_faults.try_wait(&mut self.child)?;
        if status.is_some() {
            self.live = false;
        }

        Ok(status)
    }

    /// Stops and reaps this exact child, escalating after the grace period.
    pub(crate) async fn stop(&mut self, grace: Duration) -> Result<ExitStatus, RuntimeError> {
        if !self.live {
            return self
                .process_faults
                .wait(&mut self.child)
                .await
                .map_err(RuntimeError::from);
        }

        self.stdin.take();

        match tokio::time::timeout(grace, self.process_faults.wait(&mut self.child)).await {
            Ok(status) => {
                let status = status?;
                self.live = false;

                Ok(status)
            }
            Err(_) => {
                self.process_faults.kill(&mut self.child).await?;
                let status = self.process_faults.wait(&mut self.child).await?;
                self.live = false;

                Ok(status)
            }
        }
    }

    async fn kill_and_reap(&mut self) -> Result<(), RuntimeError> {
        if self.live {
            if self.process_faults.try_wait(&mut self.child)?.is_some() {
                self.live = false;

                return Ok(());
            }

            self.process_faults.kill(&mut self.child).await?;
            self.process_faults.wait(&mut self.child).await?;
            self.live = false;
        }

        Ok(())
    }
}

/// Serves an Axum router until the supplied shutdown signal resolves.
pub async fn serve_router(
    listener: TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError> {
    let service = router.into_make_service_with_connect_info::<AcceptedSocketFacts>();

    axum::serve(listener, service)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(RuntimeError::Serve)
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
    /// Process or transport I/O failed.
    Io(std::io::Error),
    /// Framed protocol validation failed.
    Protocol(ProtocolError),
    /// PHP request-frame projection failed.
    RequestFrame(crate::PhpRequestFrameError),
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
    /// Request exchange exceeded its deadline.
    RequestTimeout,
    /// Request execution was cancelled by its caller or host shutdown.
    RequestCancelled,
    /// A lifecycle deadline cannot be represented by Tokio's monotonic clock.
    DeadlineOverflow(TimeoutPhase),
    /// The request response receiver was dropped before completion.
    ResponseReceiverClosed,
    /// The runtime supervisor is no longer available.
    SupervisorClosed,
    /// No worker generation can service admitted work.
    WorkerUnavailable,
    /// Worker stream ended before the required frame.
    UnexpectedEof,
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
            Self::MissingProgram => formatter.write_str("worker executable is required"),
            Self::ProgramMustBeAbsolute => {
                formatter.write_str("worker executable path must be absolute")
            }
            Self::Protocol(error) => write!(formatter, "worker protocol failed: {error}"),
            Self::RequestFrame(error) => write!(formatter, "PHP request mapping failed: {error}"),
            Self::RequestPayloadTooLarge { length, limit } => write!(
                formatter,
                "encoded worker request length {length} exceeds limit {limit}"
            ),
            Self::MissingPid => formatter.write_str("spawned worker has no process identifier"),
            Self::MissingStdin => formatter.write_str("spawned worker has no stdin pipe"),
            Self::MissingStdout => formatter.write_str("spawned worker has no stdout pipe"),
            Self::StartupTimeout => formatter.write_str("worker startup timed out"),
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
            Self::SupervisorClosed => formatter.write_str("worker supervisor is unavailable"),
            Self::WorkerUnavailable => formatter.write_str("no worker is available"),
            Self::UnexpectedEof => formatter.write_str("worker stream ended before completion"),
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
    child: &mut Child,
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

impl std::error::Error for RuntimeError {}

impl From<std::io::Error> for RuntimeError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ProtocolError> for RuntimeError {
    fn from(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

impl From<crate::PhpRequestFrameError> for RuntimeError {
    fn from(error: crate::PhpRequestFrameError) -> Self {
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

async fn write_frame_async<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), RuntimeError> {
    let bytes = serde_json::to_vec(value).map_err(ProtocolError::from)?;

    if bytes.len() > DEFAULT_FRAME_LIMIT {
        return Err(ProtocolError::FrameTooLarge {
            length: bytes.len(),
            limit: DEFAULT_FRAME_LIMIT,
        }
        .into());
    }

    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;

    Ok(())
}

async fn read_required<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<T, RuntimeError> {
    let mut length = [0_u8; 4];
    reader
        .read_exact(&mut length)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::UnexpectedEof => RuntimeError::UnexpectedEof,
            _ => RuntimeError::Io(error),
        })?;
    let length = u32::from_be_bytes(length) as usize;

    if length > DEFAULT_FRAME_LIMIT {
        return Err(ProtocolError::FrameTooLarge {
            length,
            limit: DEFAULT_FRAME_LIMIT,
        }
        .into());
    }

    let mut bytes = vec![0_u8; length];
    reader.read_exact(&mut bytes).await?;

    serde_json::from_slice(&bytes)
        .map_err(ProtocolError::from)
        .map_err(RuntimeError::from)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
            child,
            live: true,
            process_faults: command.process_faults.clone(),
        };

        assert!(matches!(
            retained.stop().await,
            Err(RuntimeError::SpawnCleanup(_))
        ));
        assert!(retained.is_live());
        retained.stop().await.expect("retry reaps exact child");
        assert!(!retained.is_live());
    }
}
