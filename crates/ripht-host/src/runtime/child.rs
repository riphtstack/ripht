use super::*;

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
pub(super) struct WorkerDescendants {
    /// `None` on Windows, where closing the worker's job ends every process the
    /// worker started.
    ///
    /// Elsewhere `None` for a worker that ended before its identity was read,
    /// or whose identity could not be read. The programs that worker started
    /// then stay unknown and outlive it. The identity is not read again,
    /// because the PID can name another program by then.
    pub(super) topology: Option<ProcessTopology>,
    read_at: Option<tokio::time::Instant>,
}

impl WorkerDescendants {
    /// The tree of the worker that has just started as `pid`.
    ///
    /// Its start token is read here, because a forked worker's PID can name
    /// another program as soon as the template has reaped the worker.
    pub(super) fn of(pid: NonZeroU32) -> Self {
        if cfg!(windows) {
            return Self::default();
        }

        Self {
            topology: ProcessIdentity::read(pid.get())
                .ok()
                .flatten()
                .map(ProcessTopology::rooted_at),
            read_at: None,
        }
    }

    /// Reads the tree, adding anything forked since the previous read.
    ///
    /// Costs one full process census. Parent links are the only portable way to
    /// prove descent, and they can only be walked across the whole table, so
    /// this is deliberately kept off every hot path. A failed read leaves the
    /// previously known members intact rather than forgetting them.
    fn read(&mut self) {
        self.read_at = Some(tokio::time::Instant::now());

        if let Some(topology) = self.topology.as_mut() {
            let _ = topology.refresh_descendants();
        }
    }

    /// Reports whether there is a tree that has gone unread for a full interval.
    fn is_read_due(&self, now: tokio::time::Instant) -> bool {
        self.topology.is_some()
            && self.read_at.is_none_or(|read_at| {
                now.saturating_duration_since(read_at) >= DESCENDANT_READ_INTERVAL
            })
    }

    /// Kills every remembered member that still carries its recorded identity,
    /// and logs the ones that could not be killed.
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

        for error in topology.signal_all(ProcessSignal::Kill) {
            tracing::warn!(
                target: "ripht::worker",
                event = "worker.process_left_running",
                pid = topology.root().pid().get(),
                process_pid = error.identity().pid().get(),
                "a process the worker started is still running: {error}",
            );
        }
    }
}

/// Re-reads a worker's process tree without blocking the reactor.
///
/// A census is milliseconds of synchronous work; running it on a reactor thread
/// would stall every other connection that thread is driving. The set is cloned
/// across the boundary so a runtime that refuses the blocking task leaves the
/// known members untouched.
async fn read_descendants(descendants: &mut WorkerDescendants) {
    let mut pending = descendants.clone();

    if let Ok(read) = tokio::task::spawn_blocking(move || {
        pending.read();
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
    pub(super) identity: WorkerIdentity,
    pub(super) child: WorkerProcess,
    pub(super) input: WorkerInputWriter,
    pub(super) input_owner: Option<tokio::task::JoinHandle<()>>,
    pub(super) stdout: WorkerStdout,
    /// What a canceled [`next_event`](Self::next_event) read of a frame.
    pub(super) partial_frame: PartialFrame,
    /// How the process ended; `None` until it is reaped.
    pub(super) exit_status: Option<ExitStatus>,
    pub(super) process_faults: ProcessFaults,
    pub(super) descendants: WorkerDescendants,
    pub(super) trace_state: Arc<Mutex<Option<u64>>>,
}

/// Widens `kill_on_drop` from the direct child to the tree it started.
///
/// Every teardown path in this crate ends by dropping the handle — a clean
/// stop, a forced stop, a worker that died on its own, and a slot actor that
/// panicked all converge here — so this is the one place that cannot be
/// forgotten. It runs before the fields drop, so the worker is still holding
/// its children when they are signaled and cannot fork more of them. On Windows
/// the drop closes the worker's job, which ends the tree.
impl Drop for ChildWorker {
    fn drop(&mut self) {
        self.descendants.reap();
    }
}

#[derive(Clone)]
pub(super) struct WorkerInputWriter {
    pub(super) commands: mpsc::Sender<WorkerInputCommand>,
}

/// Exact-worker handle for writing trace configuration while PHP is busy.
///
/// The shared revision lock orders each configuration frame against the
/// next request frame on the same input writer. A revision belongs to at
/// most one request boundary: `ChildWorker::execute` takes it only after its
/// request frame has been written.
#[derive(Clone)]
pub(crate) struct WorkerTraceConfigurator {
    pub(super) identity: WorkerIdentity,
    input: WorkerInputWriter,
    pending_revision: Arc<Mutex<Option<u64>>>,
}

impl WorkerTraceConfigurator {
    pub(crate) async fn configure(
        &self,
        expected: WorkerIdentity,
        revision: u64,
        frame: EncodedFrame,
    ) -> Result<(), RuntimeError> {
        if self.identity != expected {
            return Err(RuntimeError::TraceDelivery {
                revision,
                failed_slots: vec![expected.slot_id()],
            });
        }

        let mut pending = self.pending_revision.lock().await;
        self.input.configure(frame).await?;
        *pending = Some(revision);

        Ok(())
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn pending_revision(&self) -> Option<u64> {
        *self.pending_revision.lock().await
    }
}

pub(super) const WORKER_INPUT_CAPACITY: usize = 8;

impl WorkerInputWriter {
    pub(super) fn spawn<W: AsyncWrite + Unpin + Send + 'static>(
        stdin: W,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (commands, receiver) = mpsc::channel(WORKER_INPUT_CAPACITY);
        let owner = tokio::spawn(run_worker_input(stdin, receiver));

        (Self { commands }, owner)
    }

    pub(super) async fn start_request<T: Serialize + FrameBytes>(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
        frame: T,
    ) -> Result<(), RuntimeError> {
        let frame = EncodedFrame::new(frame, DEFAULT_FRAME_LIMIT)?;
        let (result, response) = oneshot::channel();

        self.send(WorkerInputCommand::Start {
            request_id,
            identity,
            frame,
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
        let frame = EncodedFrame::new(
            WorkerInputFrame::<()>::control(request_id, identity, action),
            DEFAULT_FRAME_LIMIT,
        )?;
        let (result, response) = oneshot::channel();

        self.send(WorkerInputCommand::Control {
            request_id,
            identity,
            frame,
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
    /// The input owner writes the whole frame, so it cannot interleave with a
    /// control or request frame.
    pub(super) async fn host_reply(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
        frame: EncodedFrame,
    ) -> Result<(), RuntimeError> {
        let (result, response) = oneshot::channel();

        self.send(WorkerInputCommand::HostReply {
            request_id,
            identity,
            frame,
            result,
        })
        .await?;

        response
            .await
            .map_err(|_| RuntimeError::InputWriterClosed)?
    }

    async fn configure(&self, frame: EncodedFrame) -> Result<(), RuntimeError> {
        let (result, response) = oneshot::channel();

        self.send(WorkerInputCommand::Configure { frame, result })
            .await?;

        response
            .await
            .map_err(|_| RuntimeError::InputWriterClosed)?
    }

    pub(super) async fn deactivate(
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

    pub(super) async fn close(&self) {
        let (result, response) = oneshot::channel();

        if self.send(WorkerInputCommand::Close(result)).await.is_ok() {
            let _ = response.await;
        }
    }

    pub(super) async fn send(&self, command: WorkerInputCommand) -> Result<(), RuntimeError> {
        self.commands
            .send(command)
            .await
            .map_err(|_| RuntimeError::InputWriterClosed)
    }

    #[cfg(all(test, unix))]
    pub(super) async fn pause(
        &self,
    ) -> Result<(oneshot::Receiver<()>, oneshot::Sender<()>), RuntimeError> {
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

pub(super) enum WorkerInputCommand {
    Start {
        request_id: u64,
        identity: WorkerIdentity,
        frame: EncodedFrame,
        result: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Control {
        request_id: u64,
        identity: WorkerIdentity,
        frame: EncodedFrame,
        result: oneshot::Sender<Result<(), RuntimeError>>,
    },
    HostReply {
        request_id: u64,
        identity: WorkerIdentity,
        frame: EncodedFrame,
        result: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Configure {
        frame: EncodedFrame,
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
                frame,
                result,
            } => {
                if active.is_some() {
                    let _ = result.send(Err(RuntimeError::RequestControlActive));
                    continue;
                }

                if let Err(error) = frame.write(&mut stdin).await {
                    let _ = result.send(Err(error));
                    return;
                }

                active = Some((request_id, identity));
                let _ = result.send(Ok(()));
            }
            WorkerInputCommand::Control {
                request_id,
                identity,
                frame,
                result,
            }
            | WorkerInputCommand::HostReply {
                request_id,
                identity,
                frame,
                result,
            } => {
                if active != Some((request_id, identity)) {
                    let _ = result.send(Err(RuntimeError::RequestControlInactive));
                    continue;
                }

                if let Err(error) = frame.write(&mut stdin).await {
                    let _ = result.send(Err(error));
                    return;
                }

                let _ = result.send(Ok(()));
            }
            WorkerInputCommand::Configure { frame, result } => {
                if let Err(error) = frame.write(&mut stdin).await {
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
    pub(super) request_id: u64,
    pub(super) identity: WorkerIdentity,
    pub(super) input: WorkerInputWriter,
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

/// What an idle worker does next.
pub(crate) enum IdleEvent {
    Exited(ExitStatus),
    /// Every PHP child it starts ahead of requests has booted, this many.
    ChildrenReady(u32),
}

/// Where [`ChildWorker::execute`] delivers what a request's worker produces.
pub(crate) struct RequestSinks<'a, R> {
    /// Receives each validated response frame.
    pub(crate) frames: mpsc::Sender<WorkerResponseFrame>,
    /// Receives the request-bound control handle once the request is written.
    pub(crate) control: Option<oneshot::Sender<WorkerRequestControl>>,
    /// Responds to the worker's host requests; `None` refuses them as unsupported.
    pub(crate) host_port: Option<&'a HostRequestPort>,
    /// Called with the number of prespawned PHP children the worker reports.
    pub(crate) children_ready: R,
    /// Records what the worker sends, also once nobody receives its frames.
    pub(crate) observer: Option<&'a AccessObserver>,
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
    pub(super) identity: Option<WorkerIdentity>,
    pub(super) child: WorkerProcess,
    pub(super) live: bool,
    pub(super) process_faults: ProcessFaults,
    pub(super) descendants: WorkerDescendants,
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
        if self.live {
            self.descendants.read();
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
        let mut descendants = WorkerDescendants::of(pid);
        descendants.read();

        Ok(Self {
            identity: WorkerIdentity::new(slot_id, generation, pid),
            child: WorkerProcess::Exec(child),
            input,
            input_owner: Some(input_owner),
            stdout: Box::new(stdout),
            partial_frame: PartialFrame::default(),
            exit_status: None,
            process_faults: command.process_faults.clone(),
            descendants,
            trace_state,
        })
    }

    /// Spawns a worker and validates the handshake of its exact generation,
    /// unless `canceled` ends first.
    pub(crate) async fn spawn<T: Serialize>(
        command: &WorkerCommand,
        slot_id: u32,
        generation: NonZeroU64,
        payload: T,
        timeout: Duration,
        canceled: impl std::future::Future<Output = ()>,
    ) -> Result<Self, Box<SpawnFailure>> {
        tokio::pin!(canceled);
        tokio::select! {
            biased;
            () = &mut canceled => return Err(Box::new(SpawnFailure {
                error: RuntimeError::StartupInterrupted,
                retained: None,
            })),
            () = std::future::ready(()) => {}
        }
        let deadline = tokio::time::Instant::now()
            .checked_add(timeout)
            .ok_or(SpawnFailure {
                error: RuntimeError::DeadlineOverflow(TimeoutPhase::Startup),
                retained: None,
            })?;
        command
            .ensure_executable_unchanged()
            .map_err(|error| SpawnFailure {
                error,
                retained: None,
            })?;
        #[cfg(unix)]
        if let Some(template) = command.template.as_ref() {
            let forked = tokio::select! {
                biased;
                () = &mut canceled => Err(RuntimeError::StartupInterrupted),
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

            return Self::handshake(command, slot_id, generation, launch, deadline, canceled).await;
        }

        #[cfg(unix)]
        let launch = Self::launch_unix(command, payload)?;
        #[cfg(windows)]
        let launch = Self::launch_windows(command, payload).await?;

        Self::handshake(command, slot_id, generation, launch, deadline, canceled).await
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
            error: command.not_started(error),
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
        let failure = |error| SpawnFailure {
            error,
            retained: None,
        };
        let pipes = FramePipes::create()
            .await
            .map_err(|error| failure(error.into()))?;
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
        let child = JobProcess::spawn(&launch, &pipes.client_handles())
            .map_err(|error| failure(command.not_started(error)))?;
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
        mut canceled: std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
    ) -> Result<Self, Box<SpawnFailure>> {
        let Launch {
            mut child,
            mut stdin,
            mut stdout,
            init,
        } = launch;
        let expected_identity = child
            .id()
            .and_then(NonZeroU32::new)
            .map(|pid| WorkerIdentity::new(slot_id, generation, pid));
        let mut descendants = expected_identity
            .map(|identity| WorkerDescendants::of(identity.pid()))
            .unwrap_or_default();
        let setup = async {
            let identity = expected_identity.ok_or(RuntimeError::MissingPid)?;

            if let Some(payload) = init {
                write_versioned_frame(&mut stdin, &WorkerInit::new(slot_id, generation, payload))
                    .await?;
            }
            let ready = read_handshake(&mut stdout, identity).await?;
            let identity = ready
                .ensure_valid(slot_id, generation, identity.pid())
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
            if ready.extension_fingerprint != command.extension_fingerprint {
                return Err(RuntimeError::ExtensionMismatch {
                    expected: command.extension_fingerprint.clone(),
                    actual: ready.extension_fingerprint,
                });
            }

            Ok::<_, RuntimeError>((identity, stdin, stdout))
        };
        let setup = tokio::select! {
            biased;
            () = &mut canceled => Err(RuntimeError::StartupInterrupted),
            result = tokio::time::timeout_at(deadline, setup) =>
                result.map_err(|_| RuntimeError::StartupTimeout).and_then(|result| result),
        };
        let (identity, stdin, stdout) = match setup {
            Ok(parts) => parts,
            Err(error) => {
                read_descendants(&mut descendants).await;
                let error =
                    exited_before_ready(error, command.process_faults.wait(&mut child)).await;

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
        read_descendants(&mut descendants).await;

        Ok(Self {
            identity,
            child,
            input,
            input_owner: Some(input_owner),
            stdout,
            partial_frame: PartialFrame::default(),
            exit_status: None,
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

    /// Whether the template this worker was forked from is gone; `false` for an
    /// executed worker.
    pub(crate) fn has_lost_template(&self) -> bool {
        match &self.child {
            #[cfg(unix)]
            WorkerProcess::Exec(_) => false,
            #[cfg(unix)]
            WorkerProcess::Forked(worker) => worker.has_lost_template(),
            #[cfg(windows)]
            WorkerProcess::Job(_) => false,
        }
    }

    pub(crate) fn trace_configurator(&self) -> WorkerTraceConfigurator {
        WorkerTraceConfigurator {
            identity: self.identity,
            input: self.input.clone(),
            pending_revision: Arc::clone(&self.trace_state),
        }
    }

    /// Reports whether this exact child still requires termination or reaping.
    pub(crate) fn is_live(&self) -> bool {
        self.exit_status.is_none()
    }

    /// How the process ended; `None` until it is reaped.
    pub(crate) fn exit_status(&self) -> Option<ExitStatus> {
        self.exit_status
    }

    /// Reports whether this worker's process tree has gone unread long enough
    /// to be worth another census.
    pub(crate) fn is_descendant_read_due(&self) -> bool {
        self.is_live() && self.descendants.is_read_due(tokio::time::Instant::now())
    }

    /// Re-reads this worker's process tree without stalling the reactor.
    pub(crate) async fn read_descendants(&mut self) {
        read_descendants(&mut self.descendants).await;
    }

    /// Sends one worker-scoped trace selection to this exact worker.
    pub(crate) async fn configure_trace(
        &mut self,
        revision: u64,
        frame: EncodedFrame,
    ) -> Result<(), RuntimeError> {
        self.trace_configurator()
            .configure(self.identity, revision, frame)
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
        self.descendants.read();
    }

    /// Executes one request and forwards each validated frame to the caller.
    ///
    /// A caller that drops the receiver of `frames` has lost its client. A
    /// request not sent yet then stays unsent. A running script goes on to its
    /// end, and the host discards its response. An event stream could go on
    /// forever, so its worker is told that the client left.
    ///
    /// A worker-initiated host request is not forwarded. It receives a response
    /// on the spot, through `sinks.host_port` when the request has one and with
    /// [`HostRefusal::NotSupported`] otherwise, and the worker's next frame is
    /// read only after the reply is written. A host call is not forwarded
    /// either: its handler runs while the worker's output is still read (see
    /// [`host_call_exchange`]). Reading stays in this loop, so every wait is
    /// inside the request deadline and the cancellation select.
    pub(crate) async fn execute<T, R, F>(
        &mut self,
        request_id: u64,
        payload: T,
        trace: bool,
        deadline: tokio::time::Instant,
        mut canceled: watch::Receiver<Option<WorkerStopReason>>,
        sinks: RequestSinks<'_, R>,
    ) -> Result<(), RuntimeError>
    where
        T: Serialize + FrameBytes,
        R: Fn(u32) -> F,
        F: Future<Output = ()>,
    {
        let RequestSinks {
            frames,
            control,
            host_port,
            children_ready,
            observer,
        } = sinks;
        if frames.is_closed() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let request =
            WorkerInputFrame::request(request_id, self.identity, Some(remaining), payload);
        let request = if trace { request } else { request.untraced() };
        let exchange = async {
            let expected_trace_revision = {
                let mut pending = self.trace_state.lock().await;
                self.input
                    .start_request(request_id, self.identity, request)
                    .await?;
                pending.take()
            };
            if let Some(control) = control {
                let _ = control.send(WorkerRequestControl {
                    request_id,
                    identity: self.identity,
                    input: self.input.clone(),
                });
            }
            let mut sequence = ResponseSequence::new(request_id, self.identity);
            let mut event_stream = false;
            let mut read_during_call = VecDeque::new();
            while !sequence.is_reusable() {
                let frame = match read_during_call.pop_front() {
                    Some(frame) => frame,
                    None => {
                        decode_response_frame(self.partial_frame.read(&mut self.stdout).await?)?
                    }
                };

                if let WorkerResponseFrame::ChildrenReady { identity, count } = frame
                    && identity == self.identity
                {
                    children_ready(count).await;

                    continue;
                }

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
                            port.respond(request_id, self.identity, *request, deadline)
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
                        &children_ready,
                    )
                    .await?;

                    continue;
                }

                if let WorkerResponseFrame::TraceSelectionRefused {
                    revision, refusal, ..
                } = &frame
                {
                    validate_trace_refusal(
                        request_id,
                        self.identity,
                        expected_trace_revision,
                        *revision,
                        refusal,
                    )?;
                    continue;
                }
                if let WorkerResponseFrame::Head { headers, .. } = &frame {
                    event_stream = is_event_stream(headers);
                }
                if let Some(observer) = observer {
                    observer.observe_frame(&frame)?;
                }
                let client_left = frames.send(frame).await.is_err();
                if client_left && std::mem::take(&mut event_stream) {
                    self.input
                        .control(request_id, self.identity, WorkerControlAction::ClientClosed)
                        .await?;
                }
            }
            Ok::<_, RuntimeError>(())
        };

        let result = tokio::select! {
            result = tokio::time::timeout_at(deadline, exchange) => {
                result.map_err(|_| RuntimeError::RequestTimeout).and_then(|result| result)
            }
            changed = canceled.changed() => {
                let _ = changed;

                Err(RuntimeError::RequestCanceled)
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

    /// Waits until this idle child exits or reports its prespawned PHP
    /// children. Canceling the wait loses neither.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::Protocol`] when the child writes any other frame.
    pub(crate) async fn next_event(&mut self) -> Result<IdleEvent, RuntimeError> {
        let frame = tokio::select! {
            biased;
            status = self.process_faults.wait(&mut self.child) => {
                let status = status?;
                self.exited(status);

                return Ok(IdleEvent::Exited(status));
            }
            frame = self.partial_frame.read(&mut self.stdout) => frame,
        };

        match frame.and_then(decode_response_frame) {
            Ok(WorkerResponseFrame::ChildrenReady { identity, count })
                if identity == self.identity =>
            {
                Ok(IdleEvent::ChildrenReady(count))
            }
            Ok(frame) => Err(RuntimeError::from_wire_protocol(
                ProtocolError::FrameOrder {
                    expected: "children_ready",
                    actual: frame.kind(),
                },
            )),
            // A child that closed its output is exiting; one that does not exit is stopped.
            Err(RuntimeError::UnexpectedEof | RuntimeError::Io(_)) => {
                match tokio::time::timeout(EXIT_STATUS_WAIT, self.wait()).await {
                    Ok(status) => status,
                    Err(_) => self.stop(Duration::ZERO).await,
                }
                .map(IdleEvent::Exited)
            }
            Err(error) => Err(error),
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
        if self.is_live() && status.code() == Some(PHP_HARD_MEMORY_LIMIT_EXIT) {
            tracing::warn!(
                target: "ripht::worker",
                event = "worker.hard_memory_limit",
                slot_id = self.identity.slot_id(),
                pid = self.identity.pid().get(),
                "worker exited with status 137, which PHP's hard memory limit \
                 (memory_hard_limit_percent) reports; it is replaced like any crashed worker",
            );
        }
        self.exit_status = Some(status);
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
        if let Some(status) = self.exit_status {
            self.close_input().await;

            return Ok(status);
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
        if self.is_live() {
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

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn a_workers_tree_is_left_to_its_job() {
        let pid = NonZeroU32::new(std::process::id()).expect("nonzero PID");
        let descendants = WorkerDescendants::of(pid);

        assert!(descendants.topology.is_none());
        assert!(!descendants.is_read_due(tokio::time::Instant::now()));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use tracing_subscriber::prelude::*;

    use super::*;
    use crate::logged_events::LoggedEvents;

    /// macOS lets only root read process 1, so its identity cannot be checked. It
    /// started at another time than 0, so it is never signaled.
    #[test]
    fn a_process_that_cannot_be_ended_is_logged() {
        let unreadable = ProcessIdentity::from_start_token(1, 0).expect("process identity");
        let descendants = WorkerDescendants {
            topology: Some(ProcessTopology::rooted_at(unreadable)),
            read_at: None,
        };
        let logged = LoggedEvents::default();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(logged.clone()));

        descendants.reap();

        assert_eq!(
            logged.lines(),
            [
                "WARN ripht::worker a process the worker started is still running: could not send Kill \
                 to process 1@0: could not inspect process: Operation not permitted (os error 1) \
                 event=worker.process_left_running pid=1 process_pid=1"
            ]
        );
    }
}
