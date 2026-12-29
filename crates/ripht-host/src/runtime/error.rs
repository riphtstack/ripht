use super::*;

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
    /// The worker's program could not be run.
    WorkerNotStarted {
        /// Worker executable path.
        program: PathBuf,
        /// The directory the worker runs in, if it is missing.
        missing_dir: Option<PathBuf>,
        /// Why the system refused the start.
        source: std::io::Error,
    },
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
    /// The worker, or the template workers fork from, exited before its
    /// handshake. A worker built with a Ripht version whose protocol differs from
    /// this one's also exits this way.
    WorkerExitedBeforeReady(ExitStatus),
    /// Worker startup was canceled before the server began accepting traffic.
    StartupInterrupted,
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
    /// handshake, or a worker that a roll started ended before its first request.
    WorkerStartupFailed(String),
    /// Request exchange exceeded its deadline.
    RequestTimeout,
    /// The host canceled the request: it is stopping, or it cannot use the
    /// response.
    RequestCanceled,
    /// A lifecycle deadline cannot be represented by Tokio's monotonic clock.
    DeadlineOverflow(TimeoutPhase),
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
    /// A worker template ended, and the workers it forked ended with it.
    WorkerTemplateLost,
    /// Worker pool construction policy failed.
    PoolBuild(PoolBuildError),
    /// Worker pool transition failed.
    Pool(PoolError),
    /// Bounded admission failed.
    Admission(AdmissionError),
    /// Shutdown control transition failed.
    Shutdown(ShutdownError),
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
    /// Host request identifiers are exhausted.
    RequestIdExhausted,
    /// Trace revisions cannot advance without wrapping.
    TraceRevisionExhausted,
    /// One or more live workers did not confirm the desired trace selection.
    TraceDelivery {
        /// Desired revision retained while failed workers are replaced.
        revision: u64,
        /// Every live slot that did not confirm delivery.
        failed_slots: Vec<u32>,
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
            Self::WorkerNotStarted {
                program,
                missing_dir,
                source,
            } => {
                write!(
                    formatter,
                    "cannot run {}",
                    dunce::simplified(program).display()
                )?;
                if let Some(missing_dir) = missing_dir {
                    write!(
                        formatter,
                        " in {}",
                        dunce::simplified(missing_dir).display()
                    )?;
                }
                write!(formatter, ": {source}")
            }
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
                dunce::simplified(path).display()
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
            Self::WorkerExitedBeforeReady(status) => {
                write!(
                    formatter,
                    "the worker exited before it was ready ({status}); a worker built with a Ripht \
                     version other than {} also exits this way",
                    env!("CARGO_PKG_VERSION")
                )
            }
            Self::StartupInterrupted => formatter.write_str("worker startup interrupted"),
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
            Self::RequestCanceled => formatter.write_str("worker request was canceled"),
            Self::DeadlineOverflow(phase) => {
                write!(
                    formatter,
                    "{phase:?} deadline exceeds the monotonic clock range"
                )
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
            Self::PoolBuild(error) => write!(formatter, "worker pool construction failed: {error}"),
            Self::Pool(error) => write!(formatter, "worker pool transition failed: {error}"),
            Self::Admission(error) => write!(formatter, "worker admission failed: {error}"),
            Self::Shutdown(error) => write!(formatter, "host shutdown failed: {error}"),
            Self::MissingCommands => formatter.write_str("at least one worker command is required"),
            Self::TooManyCommands => {
                formatter.write_str("worker command count exceeds protocol capacity")
            }
            Self::WorkerCommandCount { expected, actual } => write!(
                formatter,
                "worker command count {actual} does not match configured count {expected}"
            ),
            Self::MissingCommand(slot) => write!(formatter, "worker slot {slot} has no command"),
            Self::RequestIdExhausted => {
                formatter.write_str("host request identifiers are exhausted")
            }
            Self::TraceRevisionExhausted => formatter.write_str("trace revisions are exhausted"),
            Self::TraceDelivery {
                revision,
                failed_slots,
            } => {
                write!(
                    formatter,
                    "trace revision {revision} was not confirmed by worker slots \
                     {failed_slots:?}"
                )
            }
            Self::Cleanup { operation, cleanup } => write!(
                formatter,
                "worker operation failed ({operation}) and cleanup failed ({cleanup})"
            ),
            Self::StopFailures(failures) => {
                let failures: Vec<_> = failures
                    .iter()
                    .map(|(slot, reason)| format!("slot {slot}: {reason}"))
                    .collect();
                write!(
                    formatter,
                    "could not stop every worker: {}",
                    failures.join("; ")
                )
            }
            Self::SpawnCleanup(failures) => write!(
                formatter,
                "could not clean up a worker that did not start: {}",
                failures.join("; ")
            ),
        }
    }
}

pub(super) async fn reap_failed_spawn(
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
pub(super) fn describe_runtime_mismatch(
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

pub(super) fn validate_trace_refusal(
    request_id: u64,
    identity: WorkerIdentity,
    expected_revision: Option<u64>,
    trace_revision: u64,
    refusal: &TraceSelectionRefusal,
) -> Result<(), RuntimeError> {
    if expected_revision != Some(trace_revision) {
        return Err(RuntimeError::from_wire_protocol(
            ProtocolError::TraceSelectionRevision {
                expected: expected_revision.unwrap_or_default(),
                actual: trace_revision,
            },
        ));
    }

    tracing::warn!(
        target: "ripht::trace",
        event = "trace.selection_refused",
        request_id,
        slot_id = identity.slot_id(),
        generation = identity.generation().get(),
        pid = identity.pid().get(),
        trace_revision,
        refusal = ?refusal,
    );

    Ok(())
}

impl std::error::Error for RuntimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error)
            | Self::WorkerNotStarted { source: error, .. }
            | Self::WorkerApplicationStdout(error) => error.source(),
            Self::Protocol(error) => error.source(),
            Self::RequestFrame(error) => error.source(),
            Self::PoolBuild(error) => error.source(),
            Self::Pool(error) => error.source(),
            Self::Admission(error) => error.source(),
            Self::Shutdown(error) => error.source(),
            Self::Cleanup { operation, .. } => operation.source(),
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

impl From<ShutdownError> for RuntimeError {
    fn from(error: ShutdownError) -> Self {
        Self::Shutdown(error)
    }
}

/// Longest fingerprint, in characters, that a mismatch message prints.
pub(super) const FINGERPRINT_DISPLAY_LEN: usize = 128;

/// Cuts `fingerprint` to [`FINGERPRINT_DISPLAY_LEN`] characters and marks the cut.
///
/// A worker chooses the fingerprint it reports, so the message bounds what it
/// prints. The error still holds the whole string.
pub(super) fn shortened(fingerprint: &str) -> std::borrow::Cow<'_, str> {
    cut(fingerprint, FINGERPRINT_DISPLAY_LEN)
}

/// The most of a worker's startup failure an error prints, in characters.
pub(super) const STARTUP_FAILURE_DISPLAY_LEN: usize = 1024;

/// Cuts `text` to `length` characters and marks the cut.
pub(super) fn cut(text: &str, length: usize) -> std::borrow::Cow<'_, str> {
    match text.char_indices().nth(length) {
        Some((end, _)) => std::borrow::Cow::Owned(format!("{}...", &text[..end])),
        None => std::borrow::Cow::Borrowed(text),
    }
}
