//! Concurrent host runtime.
//!
//! [`HostRuntime`] owns request admission, payload projection through
//! [`RuntimeAdapter`], and the supervisor task that leases work to child
//! workers. Submodules `slot` and `supervisor` hold the actor internals.

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};

use crate::protocol::{
    DEFAULT_FRAME_LIMIT, ProtocolError, WorkerResponseFrame,
    validate_worker_request_size_with_limit,
};
use crate::runtime::{RuntimeError, WorkerCommand, WorkerRequestControl};
use crate::{
    ControlSnapshot, PoolConfig, ServePlan, ServeRequest, ServeResolver, ShutdownRequest,
    WorkerCount, WorkerPool, WorkerState, WorkerStatus,
};

/// The application seam: turns one HTTP request into a worker payload and
/// its response frames into a response.
///
/// One adapter instance handles one request (the factory you give
/// [`host_router`](crate::host_router) is called per request). The host
/// drives it in a fixed order:
///
/// ```text
/// project(request) → payload            once
/// [control(sender)]                     once, only if accepts_control()
/// emit(&frame)                          per validated frame, in order
/// finish() → response                   once, after RequestDone
/// ```
///
/// Frames arriving at `emit` are already identity- and sequence-validated:
/// `Head`, `Body`* (with `Flush` possibly interleaved), then
/// `ResponseEnd` — the complete-the-HTTP-response signal while worker
/// cleanup continues — or `ResponseAbort` on failure, then `RequestDone`.
/// Handle the frames you care about and ignore the rest.
///
/// # Examples
///
/// An adapter that forwards the request as JSON and collects the body:
///
/// ```no_run
/// use ripht_server::{DynamicRequest, RuntimeAdapter, RuntimeError, WorkerResponseFrame};
///
/// #[derive(Default)]
/// struct Collect(Vec<u8>);
///
/// impl RuntimeAdapter<DynamicRequest> for Collect {
///     type Payload = serde_json::Value;
///     type Response = Vec<u8>;
///
///     fn project(&mut self, req: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
///         Ok(serde_json::json!({ "path": req.path }))
///     }
///     fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
///         if let WorkerResponseFrame::Body { bytes, .. } = frame {
///             self.0.extend_from_slice(bytes);
///         }
///         Ok(())
///     }
///     fn finish(self) -> Result<Self::Response, RuntimeError> {
///         Ok(self.0)
///     }
/// }
/// ```
pub trait RuntimeAdapter<Request>: Sized {
    /// Serializable payload delivered to an application worker.
    type Payload: Serialize;
    /// Host-defined response produced after the complete frame sequence.
    type Response;

    /// Projects a host request into the worker protocol payload.
    fn project(&mut self, request: Request) -> Result<Self::Payload, RuntimeError>;

    /// Reports whether this adapter consumes a cooperative control handle.
    fn accepts_control(&self) -> bool {
        false
    }

    /// Receives a request-bound control sender when [`Self::accepts_control`] is true.
    fn control(&mut self, _control: WorkerRequestControl) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// Consumes one identity- and sequence-validated response frame.
    fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError>;

    /// Finishes response projection after `RequestDone`.
    fn finish(self) -> Result<Self::Response, RuntimeError>;
}

/// Immutable host, queue, and exact-worker status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostStatus {
    /// Current shutdown control state.
    pub control: ControlSnapshot,
    /// Fixed worker slots in slot order.
    pub workers: Vec<WorkerStatus>,
    /// Number of admitted requests awaiting a lease.
    pub queued: usize,
    /// Detached response-completion failures observed by the host.
    pub background_failures: u64,
}

/// Completed shutdown state and requests not dispatched before termination.
#[derive(Clone, Debug)]
pub struct ShutdownOutcome {
    /// Final stopped control state.
    pub snapshot: ControlSnapshot,
    /// Request identifiers abandoned by forced or deadline-driven termination.
    pub abandoned_request_ids: Vec<u64>,
}

/// Concurrent owner of request resolution, bounded admission, and worker actors.
///
/// Dropping the final handle requests best-effort forced cleanup on the active
/// Tokio runtime. Call [`Self::shutdown`] when confirmed process reaping matters.
pub struct HostRuntime<I, P> {
    resolver: ServeResolver,
    admission: mpsc::UnboundedSender<AdmissionCommand<P>>,
    control: mpsc::Sender<ControlCommand>,
    status: watch::Receiver<HostStatus>,
    capacity: Arc<AdmissionCapacity>,
    request_timeout: Duration,
    frame_limit: usize,
    background_failures: BackgroundFailures,
    maintenance: mpsc::UnboundedSender<()>,
    _init: Arc<I>,
}

#[derive(Clone)]
pub(crate) struct BackgroundFailures(Arc<AtomicU64>);

impl BackgroundFailures {
    fn new() -> Self {
        Self(Arc::new(AtomicU64::new(0)))
    }

    pub(crate) fn record(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn count(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub(crate) struct AdmissionReservation {
    permit: AdmissionPermit,
    deadline: tokio::time::Instant,
}

impl AdmissionReservation {
    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }
}

struct AdmissionCapacity {
    total: usize,
    limit: AtomicUsize,
    used: AtomicUsize,
}

impl AdmissionCapacity {
    fn new(total: usize) -> Arc<Self> {
        Arc::new(Self {
            total,
            limit: AtomicUsize::new(total),
            used: AtomicUsize::new(0),
        })
    }

    fn try_acquire(self: &Arc<Self>) -> Result<AdmissionPermit, RuntimeError> {
        loop {
            let used = self.used.load(Ordering::SeqCst);
            if used >= self.limit.load(Ordering::SeqCst) {
                return Err(RuntimeError::Admission(crate::AdmissionError::QueueFull));
            }
            let next = used + 1;
            if self
                .used
                .compare_exchange(used, next, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                continue;
            }
            if next <= self.limit.load(Ordering::SeqCst) {
                return Ok(AdmissionPermit {
                    capacity: Arc::clone(self),
                });
            }

            self.used.fetch_sub(1, Ordering::SeqCst);
            return Err(RuntimeError::Admission(crate::AdmissionError::QueueFull));
        }
    }

    fn reconcile(&self, unavailable_workers: usize) {
        self.limit.store(
            self.total.saturating_sub(unavailable_workers),
            Ordering::SeqCst,
        );
    }
}

struct AdmissionPermit {
    capacity: Arc<AdmissionCapacity>,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        let previous = self.capacity.used.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(previous > 0, "admission permit count underflow");
    }
}

/// Shared concurrent host handle used by Axum state.
pub type SharedHostRuntime<I, P> = Arc<HostRuntime<I, P>>;

impl<I, P> HostRuntime<I, P>
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
{
    /// Starts every configured slot and validates each worker handshake.
    ///
    /// `commands` supplies one [`WorkerCommand`](crate::WorkerCommand) per
    /// worker slot: its length **must equal** the pool's fixed worker
    /// count, or startup fails with
    /// [`RuntimeError::WorkerCommandCount`](crate::RuntimeError) before
    /// anything spawns. Each worker must complete the
    /// `WorkerInit`/`WorkerReady` handshake within the pool's startup
    /// timeout.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::MissingCommands`](crate::RuntimeError) for an empty
    /// command list, [`RuntimeError::TooManyCommands`](crate::RuntimeError)
    /// past `u32::MAX`, [`RuntimeError::WorkerCommandCount`](crate::RuntimeError)
    /// on the count mismatch; spawn, handshake, and protocol failures
    /// surface as their respective [`RuntimeError`](crate::RuntimeError)
    /// variants.
    pub async fn start(
        config: PoolConfig,
        commands: Vec<WorkerCommand>,
        init: I,
        resolver: ServeResolver,
    ) -> Result<Self, RuntimeError> {
        let command_count =
            u32::try_from(commands.len()).map_err(|_| RuntimeError::TooManyCommands)?;
        let count = NonZeroU32::new(command_count).ok_or(RuntimeError::MissingCommands)?;
        let pool = match config.workers() {
            WorkerCount::Fixed(expected) if expected == count => {
                WorkerPool::from_fixed(config.clone())?
            }
            WorkerCount::Fixed(expected) => {
                return Err(RuntimeError::WorkerCommandCount {
                    expected: expected.get(),
                    actual: count.get(),
                });
            }
            WorkerCount::Auto => WorkerPool::from_auto(config.clone(), || count)?,
        };
        let commands = commands
            .into_iter()
            .enumerate()
            .map(|(slot, command)| (slot as u32, command))
            .collect::<BTreeMap<_, _>>();
        let init = Arc::new(init);
        let initial_status = host_status(&pool);
        let (status_tx, status) = watch::channel(initial_status);
        let total_capacity = (count.get() as usize)
            .checked_add(config.queue().get() as usize)
            .ok_or(RuntimeError::TooManyCommands)?;
        let capacity = AdmissionCapacity::new(total_capacity);
        let background_failures = BackgroundFailures::new();
        let request_timeout = config.request_timeout();
        let (admission, admission_rx) = mpsc::unbounded_channel();
        let (maintenance, maintenance_rx) = mpsc::unbounded_channel();
        let (control, control_rx) = mpsc::channel(8);
        let (ready_tx, ready_rx) = oneshot::channel();

        tokio::spawn(run_supervisor(Supervisor {
            config,
            pool,
            commands,
            init: Arc::clone(&init),
            admission_rx,
            maintenance_rx,
            control_rx,
            status_tx,
            ready_tx,
            capacity: Arc::clone(&capacity),
        }));
        ready_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)??;

        Ok(Self {
            resolver,
            admission,
            control,
            status,
            capacity,
            request_timeout,
            frame_limit: DEFAULT_FRAME_LIMIT,
            background_failures,
            maintenance,
            _init: init,
        })
    }

    /// Resolves a request without executing PHP or reading a static body.
    pub fn resolve(&self, request: &ServeRequest) -> ServePlan {
        self.resolver.resolve(request)
    }

    /// Projects, admits, dispatches, and completes one dynamic request.
    pub async fn dispatch<Request, Adapter>(
        &self,
        request: Request,
        adapter: Adapter,
    ) -> Result<Adapter::Response, RuntimeError>
    where
        Adapter: RuntimeAdapter<Request, Payload = P> + Send,
    {
        let reservation = self.try_reserve()?;

        self.dispatch_reserved(reservation, request, adapter).await
    }

    pub(crate) fn try_reserve(&self) -> Result<AdmissionReservation, RuntimeError> {
        if !self.status.borrow().control.admits_work() {
            return Err(RuntimeError::Admission(crate::AdmissionError::Draining));
        }
        if self
            .status
            .borrow()
            .workers
            .iter()
            .all(|worker| matches!(worker.state, WorkerState::Dead | WorkerState::Unavailable))
        {
            return Err(RuntimeError::WorkerUnavailable);
        }
        reserve_admission(&self.capacity, self.request_timeout)
    }

    pub(crate) async fn dispatch_reserved<Request, Adapter>(
        &self,
        reservation: AdmissionReservation,
        request: Request,
        adapter: Adapter,
    ) -> Result<Adapter::Response, RuntimeError>
    where
        Adapter: RuntimeAdapter<Request, Payload = P> + Send,
    {
        let mut dispatch = self
            .begin_dispatch_reserved(reservation, request, adapter, false)
            .await?;
        while let Some(frame) = dispatch.next_frame().await {
            if let Err(operation) = dispatch.emit(&frame) {
                return Err(dispatch.abort_cleanup(operation).await);
            }
        }

        dispatch.finish().await
    }

    pub(crate) async fn begin_dispatch_reserved<Request, Adapter>(
        &self,
        reservation: AdmissionReservation,
        request: Request,
        mut adapter: Adapter,
        require_control: bool,
    ) -> Result<OwnedDispatch<Request, Adapter>, RuntimeError>
    where
        Adapter: RuntimeAdapter<Request, Payload = P> + Send,
    {
        let payload = adapter.project(request)?;
        validate_payload_size(&payload, self.frame_limit)?;
        let (frames_tx, frames_rx) = mpsc::channel(1);
        let (completion_tx, completion_rx) = oneshot::channel();
        let wants_control = require_control || adapter.accepts_control();
        let (worker_control_tx, worker_control_rx) = if wants_control {
            let (sender, receiver) = oneshot::channel();
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (admitted_tx, admitted_rx) = oneshot::channel();
        let command = AdmissionCommand {
            work: Work {
                payload,
                frames: frames_tx,
                cancel_tx: cancel_tx.clone(),
                cancelled: cancel_rx,
                completion: completion_tx,
                worker_control: worker_control_tx,
                _permit: reservation.permit,
                deadline: reservation.deadline,
            },
            admitted: admitted_tx,
        };

        let mut cancellation = CancellationGuard::new(cancel_tx, self.maintenance.clone());
        self.admission
            .send(command)
            .map_err(|_| RuntimeError::SupervisorClosed)?;
        admitted_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)??;
        let mut control = None;
        if let Some(worker_control_rx) = worker_control_rx {
            let worker_control = match worker_control_rx.await {
                Ok(control) => control,
                Err(_) => {
                    completion_rx
                        .await
                        .map_err(|_| RuntimeError::SupervisorClosed)??;

                    return Err(RuntimeError::ControlReceiverClosed);
                }
            };
            if adapter.accepts_control()
                && let Err(operation) = adapter.control(worker_control.clone())
            {
                cancellation.cancel();
                let cleanup = completion_rx
                    .await
                    .map_err(|_| RuntimeError::SupervisorClosed);

                return match cleanup {
                    Ok(Ok(())) => Err(operation),
                    Ok(Err(cleanup)) | Err(cleanup) => Err(RuntimeError::Cleanup {
                        operation: Box::new(operation),
                        cleanup: Box::new(cleanup),
                    }),
                };
            }
            control = Some(worker_control);
        }
        Ok(OwnedDispatch {
            adapter: Some(adapter),
            frames: frames_rx,
            completion: Some(completion_rx),
            cancellation,
            control,
            _request: PhantomData,
            background_failures: self.background_failures.clone(),
        })
    }

    /// Returns a point-in-time host and worker snapshot without waiting on work.
    pub fn status(&self) -> HostStatus {
        let mut status = self.status.borrow().clone();
        status.background_failures = self.background_failures.count();
        status
    }

    /// Begins or tightens shutdown without waiting for worker termination.
    pub async fn request_shutdown(
        &self,
        request: ShutdownRequest,
    ) -> Result<ControlSnapshot, RuntimeError> {
        let (result_tx, result_rx) = oneshot::channel();

        self.control
            .send(ControlCommand::RequestShutdown {
                request,
                result: result_tx,
            })
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?;

        result_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?
    }

    /// Waits until all exact child processes are reaped.
    pub async fn wait_stopped(&self) -> Result<ShutdownOutcome, RuntimeError> {
        let (result_tx, result_rx) = oneshot::channel();

        self.control
            .send(ControlCommand::WaitStopped(result_tx))
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?;

        result_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?
    }

    /// Requests shutdown and waits until all exact child processes are reaped.
    pub async fn shutdown(
        &self,
        request: ShutdownRequest,
    ) -> Result<ShutdownOutcome, RuntimeError> {
        self.request_shutdown(request).await?;
        self.wait_stopped().await
    }
}

fn validate_payload_size<T: Serialize + ?Sized>(
    payload: &T,
    limit: usize,
) -> Result<(), RuntimeError> {
    match validate_worker_request_size_with_limit(payload, limit) {
        Err(ProtocolError::FrameTooLarge { length, limit }) => {
            Err(RuntimeError::RequestPayloadTooLarge { length, limit })
        }
        Err(error) => Err(error.into()),
        Ok(()) => Ok(()),
    }
}

fn reserve_admission(
    capacity: &Arc<AdmissionCapacity>,
    timeout: Duration,
) -> Result<AdmissionReservation, RuntimeError> {
    let permit = capacity.try_acquire()?;
    let deadline = crate::lifecycle::tokio_deadline_after(tokio::time::Instant::now(), timeout)
        .map_err(|_| RuntimeError::DeadlineOverflow(crate::TimeoutPhase::Request))?;

    Ok(AdmissionReservation { permit, deadline })
}

struct CancellationGuard {
    sender: watch::Sender<bool>,
    maintenance: mpsc::UnboundedSender<()>,
    armed: bool,
}

impl CancellationGuard {
    fn new(sender: watch::Sender<bool>, maintenance: mpsc::UnboundedSender<()>) -> Self {
        Self {
            sender,
            maintenance,
            armed: true,
        }
    }

    fn cancel(&mut self) {
        let _ = self.sender.send(true);
        let _ = self.maintenance.send(());
        self.armed = false;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancellationGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.sender.send(true);
            let _ = self.maintenance.send(());
        }
    }
}

pub(crate) struct OwnedDispatch<Request, Adapter> {
    adapter: Option<Adapter>,
    frames: mpsc::Receiver<WorkerResponseFrame>,
    completion: Option<oneshot::Receiver<Result<(), RuntimeError>>>,
    cancellation: CancellationGuard,
    control: Option<WorkerRequestControl>,
    _request: PhantomData<fn(Request)>,
    background_failures: BackgroundFailures,
}

impl<Request, Adapter> OwnedDispatch<Request, Adapter>
where
    Adapter: RuntimeAdapter<Request>,
{
    pub(crate) async fn next_frame(&mut self) -> Option<WorkerResponseFrame> {
        self.frames.recv().await
    }

    pub(crate) fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        self.adapter
            .as_mut()
            .expect("owned dispatch adapter")
            .emit(frame)
    }

    pub(crate) fn control(&self) -> Option<WorkerRequestControl> {
        self.control.clone()
    }

    pub(crate) fn background_failures(&self) -> BackgroundFailures {
        self.background_failures.clone()
    }

    pub(crate) async fn finish(mut self) -> Result<Adapter::Response, RuntimeError> {
        self.await_completion().await?;
        self.cancellation.disarm();
        self.adapter
            .take()
            .expect("owned dispatch adapter")
            .finish()
    }

    pub(crate) async fn abort_cleanup(mut self, operation: RuntimeError) -> RuntimeError {
        self.cancellation.cancel();
        match self.await_completion().await {
            Ok(()) => operation,
            Err(cleanup) => RuntimeError::Cleanup {
                operation: Box::new(operation),
                cleanup: Box::new(cleanup),
            },
        }
    }

    async fn await_completion(&mut self) -> Result<(), RuntimeError> {
        self.completion
            .take()
            .expect("owned dispatch completion")
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?
    }
}

struct Work<P> {
    payload: P,
    frames: mpsc::Sender<WorkerResponseFrame>,
    cancel_tx: watch::Sender<bool>,
    cancelled: watch::Receiver<bool>,
    completion: oneshot::Sender<Result<(), RuntimeError>>,
    worker_control: Option<oneshot::Sender<WorkerRequestControl>>,
    _permit: AdmissionPermit,
    deadline: tokio::time::Instant,
}

struct AdmissionCommand<P> {
    work: Work<P>,
    admitted: oneshot::Sender<Result<u64, RuntimeError>>,
}

enum ShutdownCompletion {
    Success(ShutdownOutcome),
    Failure(Vec<(u32, String)>),
}

impl ShutdownCompletion {
    fn send(&self, waiter: oneshot::Sender<Result<ShutdownOutcome, RuntimeError>>) {
        let result = match self {
            Self::Success(outcome) => Ok(outcome.clone()),
            Self::Failure(failures) => Err(RuntimeError::StopFailures(failures.clone())),
        };
        let _ = waiter.send(result);
    }
}

mod slot;
mod supervisor;

use supervisor::{ControlCommand, Supervisor, host_status, run_supervisor};

#[cfg(test)]
mod tests;
