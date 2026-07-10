use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use axum::Router;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::protocol::{
    DEFAULT_FRAME_LIMIT, ProtocolError, WorkerIdentity, WorkerInit, WorkerReady, WorkerRequest,
    WorkerResponseFrame,
};
use crate::worker::ResponseSequence;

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
}

impl WorkerCommand {
    /// Creates a worker command for a nonempty executable path.
    pub fn new(program: PathBuf) -> Result<Self, RuntimeError> {
        if program.as_os_str().is_empty() {
            return Err(RuntimeError::MissingProgram);
        }

        Ok(Self {
            program,
            args: Vec::new(),
            env: BTreeMap::new(),
            current_dir: None,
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
pub struct ChildWorker {
    identity: WorkerIdentity,
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    live: bool,
}

impl ChildWorker {
    /// Spawns and validates one exact worker generation handshake.
    pub async fn spawn<T: Serialize>(
        command: &WorkerCommand,
        slot_id: u32,
        generation: NonZeroU64,
        payload: T,
        timeout: Duration,
    ) -> Result<Self, RuntimeError> {
        let mut process = Command::new(&command.program);
        process
            .args(&command.args)
            .envs(&command.env)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        if let Some(current_dir) = command.current_dir.as_ref() {
            process.current_dir(current_dir);
        }

        let mut child = process.spawn()?;
        let setup = async {
            let pid = child
                .id()
                .and_then(NonZeroU32::new)
                .ok_or(RuntimeError::MissingPid)?;
            let mut stdin = child.stdin.take().ok_or(RuntimeError::MissingStdin)?;
            let mut stdout = child.stdout.take().ok_or(RuntimeError::MissingStdout)?;

            write_frame_async(&mut stdin, &WorkerInit::new(slot_id, generation, payload)).await?;
            let ready: WorkerReady = tokio::time::timeout(timeout, read_required(&mut stdout))
                .await
                .map_err(|_| RuntimeError::StartupTimeout)??;
            let identity = ready.validate(slot_id, generation, pid)?;

            Ok::<_, RuntimeError>((identity, stdin, stdout))
        }
        .await;
        let (identity, stdin, stdout) = match setup {
            Ok(parts) => parts,
            Err(error) => {
                reap_failed_spawn(&mut child).await;

                return Err(error);
            }
        };

        Ok(Self {
            identity,
            child,
            stdin,
            stdout,
            live: true,
        })
    }

    /// Returns the exact live child identity.
    pub fn identity(&self) -> WorkerIdentity {
        self.identity
    }

    /// Reports whether this exact child still requires termination or reaping.
    pub fn is_live(&self) -> bool {
        self.live
    }

    /// Executes one request and forwards each validated frame to the caller.
    pub async fn execute<T: Serialize>(
        &mut self,
        request_id: u64,
        payload: T,
        timeout: Duration,
        mut emit: impl FnMut(&WorkerResponseFrame) -> Result<(), RuntimeError>,
    ) -> Result<(), RuntimeError> {
        let request = WorkerRequest {
            request_id,
            identity: self.identity,
            payload,
        };

        if let Err(error) = write_frame_async(&mut self.stdin, &request).await {
            let _ = self.kill_and_reap().await;

            return Err(error);
        }

        let exchange = async {
            let mut sequence = ResponseSequence::new(request_id, self.identity);
            while !sequence.is_reusable() {
                let frame = read_required(&mut self.stdout).await?;
                sequence.accept(&frame)?;
                emit(&frame)?;
            }

            Ok::<_, RuntimeError>(())
        };

        match tokio::time::timeout(timeout, exchange).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                let _ = self.kill_and_reap().await;

                Err(error)
            }
            Err(_) => {
                self.kill_and_reap().await?;

                Err(RuntimeError::RequestTimeout)
            }
        }
    }

    /// Collects validated frames for smoke tests and bounded control responses.
    pub async fn execute_collect<T: Serialize>(
        &mut self,
        request_id: u64,
        payload: T,
        timeout: Duration,
    ) -> Result<Vec<WorkerResponseFrame>, RuntimeError> {
        let mut frames = Vec::new();

        self.execute(request_id, payload, timeout, |frame| {
            frames.push(frame.clone());

            Ok(())
        })
        .await?;

        Ok(frames)
    }

    /// Stops and reaps this exact child, escalating after the grace period.
    pub async fn stop(mut self, grace: Duration) -> Result<ExitStatus, RuntimeError> {
        if !self.live {
            return self.child.wait().await.map_err(RuntimeError::from);
        }

        drop(self.stdin);

        match tokio::time::timeout(grace, self.child.wait()).await {
            Ok(status) => {
                self.live = false;

                Ok(status?)
            }
            Err(_) => {
                self.child.kill().await?;
                let status = self.child.wait().await?;
                self.live = false;

                Ok(status)
            }
        }
    }

    async fn kill_and_reap(&mut self) -> Result<(), RuntimeError> {
        if self.live {
            if self.child.try_wait()?.is_some() {
                self.live = false;

                return Ok(());
            }

            self.child.kill().await?;
            self.child.wait().await?;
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
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(RuntimeError::Serve)
}

/// Fake initialization payload used only by the generic host smoke.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SmokeInit {
    /// Arbitrary application label proving host payload transport.
    pub application: String,
}

/// Fake request used only by the generic host smoke.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SmokeRequest {
    /// Request path interpreted by the fake child.
    pub path: String,
}

/// Concrete host runtime failure.
#[derive(Debug)]
pub enum RuntimeError {
    /// Worker executable path is empty.
    MissingProgram,
    /// Process or transport I/O failed.
    Io(std::io::Error),
    /// Framed protocol validation failed.
    Protocol(ProtocolError),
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
    /// Worker stream ended before the required frame.
    UnexpectedEof,
    /// Axum server failed.
    Serve(std::io::Error),
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "worker I/O failed: {error}"),
            Self::MissingProgram => formatter.write_str("worker executable is required"),
            Self::Protocol(error) => write!(formatter, "worker protocol failed: {error}"),
            Self::MissingPid => formatter.write_str("spawned worker has no process identifier"),
            Self::MissingStdin => formatter.write_str("spawned worker has no stdin pipe"),
            Self::MissingStdout => formatter.write_str("spawned worker has no stdout pipe"),
            Self::StartupTimeout => formatter.write_str("worker startup timed out"),
            Self::RequestTimeout => formatter.write_str("worker request timed out"),
            Self::UnexpectedEof => formatter.write_str("worker stream ended before completion"),
            Self::Serve(error) => write!(formatter, "HTTP server failed: {error}"),
        }
    }
}

async fn reap_failed_spawn(child: &mut Child) {
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
    }

    let _ = child.wait().await;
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
