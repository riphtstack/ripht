//! Responds to the requests a PHP native function makes of the host.
//!
//! A worker that is blocked inside a request writes a
//! [`WorkerResponseFrame::HostRequest`](ripht_php_protocol::WorkerResponseFrame)
//! and waits for one reply. `ChildWorker::execute` reads it in the same loop
//! that reads the response, hands it to a [`HostRequestPort`], and writes the
//! returned [`HostDecision`] back. The port never touches the worker pool and
//! takes no lock a request holds:
//!
//! ```text
//! status   watch snapshot ── read, no await
//! drain    ControlCommand::RequestShutdown ──► supervisor  (verdict cached once)
//! recycle  ControlCommand::RecycleWorker   ──► supervisor  (flag only, no await there)
//! ```
//!
//! Every wait on the supervisor is bounded by `min(RESPONSE_BOUND, remaining
//! request time / 2)`, so a busy supervisor turns into a typed deferral the
//! worker can show to PHP instead of a request that runs out its deadline.
//!
//! A [`WorkerResponseFrame::HostCall`](ripht_php_protocol::WorkerResponseFrame)
//! runs a registered handler instead, through [`HostRequestPort::call`]:
//!
//! ```text
//! call   phase ── handler by name ── spawn ── await until min(wait, deadline)
//!                                             (future dropped: task aborted)
//! ```

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use axum::body::Bytes;
use ripht_php_protocol::{
    HostCallFailure, HostCallResult, HostDecision, HostDeferral, HostPhase, HostRefusal,
    HostRequestKind, HostStatusFacts, HostWorkerCounts, WorkerIdentity, ensure_host_call_payload,
};
use tokio::sync::{OnceCell, mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use tokio::time::{Instant, timeout, timeout_at};

use super::supervisor::ControlCommand;
use super::{ListenerStop, ShutdownScope, begin_shutdown};
use crate::host_call::{HostCall, HostCalls};
use crate::mount::panic_message;
use crate::runtime::RuntimeError;
use crate::status::{HostSnapshotPublication, HostSnapshotUnavailable, latest_snapshot};
use crate::{HostSnapshot, ShutdownPhase, ShutdownRequest, WorkerState};

/// Longest the port waits on the supervisor for one host request.
///
/// A fixed bound, not configuration: it exists so a worker blocked on the
/// response is released well inside its own request deadline.
const RESPONSE_BOUND: Duration = Duration::from_secs(1);

/// Shutdown reason recorded for a drain requested through the port.
const DRAIN_REASON: &str = "php host drain";

/// Responds to worker-initiated host requests for one host.
///
/// One port serves every request of a host, which is what lets a drain
/// requested from PHP be idempotent across requests. It holds only weak
/// handles to the control channel and the listener stop; see
/// `HostControl::host_request_port`.
#[derive(Clone)]
pub(crate) struct HostRequestPort {
    inner: Arc<Inner>,
}

struct Inner {
    control: mpsc::WeakSender<ControlCommand>,
    listener_stop: Weak<Mutex<Option<ListenerStop>>>,
    status: watch::Receiver<HostSnapshotPublication>,
    /// First terminal response to a drain request.
    ///
    /// Only an accepted or refused drain is stored. A deferral leaves the cell
    /// empty, so the next request tries again.
    drain: OnceCell<HostDecision>,
    grace: Duration,
    calls: HostCalls,
}

impl HostRequestPort {
    /// Creates a port over weak handles to the host's control surface.
    ///
    /// `grace` is the soft deadline of a drain requested through the port, and
    /// twice it the hard deadline. A zero grace is an immediate cancel, the
    /// same as the pool's own zero-grace shutdown: the request that asked is
    /// canceled along with the rest.
    pub(super) fn new(
        control: &mpsc::Sender<ControlCommand>,
        listener_stop: &Arc<Mutex<Option<ListenerStop>>>,
        status: watch::Receiver<HostSnapshotPublication>,
        grace: Duration,
        calls: HostCalls,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                control: control.downgrade(),
                listener_stop: Arc::downgrade(listener_stop),
                status,
                drain: OnceCell::new(),
                grace,
                calls,
            }),
        }
    }

    /// Runs the handler registered under `name` for one host call of the
    /// request that owns the lease.
    ///
    /// The handler runs on its own task and is awaited until `wait` or
    /// `deadline`, whichever comes first. Dropping the returned future aborts
    /// the task, which is how a request that stops waiting stops its handler.
    pub(crate) async fn call(
        &self,
        request_id: u64,
        name: &str,
        payload: Vec<u8>,
        wait: Duration,
        deadline: Instant,
    ) -> HostCallResult {
        if self.is_stopping() {
            return HostCallResult::failed(HostCallFailure::ShuttingDown, "the host is stopping");
        }

        let Some(handler) = self.inner.calls.get(name) else {
            return HostCallResult::failed(
                HostCallFailure::UnknownCall,
                format!("no host call is registered as {name:?}"),
            );
        };

        if let Err(error) = ensure_host_call_payload(&payload) {
            return HostCallResult::failed(HostCallFailure::PayloadTooLarge, error.to_string());
        }

        // The request's deadline wins a tie, as it does in the worker's wait.
        let (bound, expired, why) = match Instant::now().checked_add(wait) {
            Some(end) if end < deadline => (
                end,
                HostCallFailure::Timeout,
                "the handler did not respond within the call's wait",
            ),
            _ => (
                deadline,
                HostCallFailure::DeadlineExceeded,
                "the request's deadline passed before the handler responded",
            ),
        };
        // The handler is called inside the task, so a panic before it returns
        // its future is a `JoinError` like one while it runs.
        let handler = Arc::clone(handler);
        let call = HostCall::new(request_id, Bytes::from(payload));
        let task = tokio::spawn(async move { handler(call).await });
        let _abort = AbortOnDrop(task.abort_handle());

        match timeout_at(bound, task).await {
            Ok(Ok(Ok(reply))) => match ensure_host_call_payload(&reply) {
                Ok(()) => HostCallResult::Ok {
                    payload: reply.into(),
                },
                Err(error) => HostCallResult::failed(
                    HostCallFailure::PayloadTooLarge,
                    format!("the handler's reply: {error}"),
                ),
            },
            Ok(Ok(Err(message))) => HostCallResult::failed(HostCallFailure::HandlerFailed, message),
            Ok(Err(joined)) if joined.is_panic() => HostCallResult::failed(
                HostCallFailure::HandlerPanicked,
                panic_message(joined.into_panic()),
            ),
            Ok(Err(_)) => HostCallResult::failed(
                HostCallFailure::ShuttingDown,
                "the host runtime is stopping",
            ),
            Err(_) => HostCallResult::failed(expired, why),
        }
    }

    /// Whether the host is canceling, forced, or stopped, or its status channel
    /// has closed.
    fn is_stopping(&self) -> bool {
        match latest_snapshot(&self.inner.status) {
            Ok(snapshot) => matches!(
                snapshot.phase(),
                ShutdownPhase::Canceling | ShutdownPhase::Forced | ShutdownPhase::Stopped
            ),
            Err(unavailable) => matches!(unavailable, HostSnapshotUnavailable::Closed { .. }),
        }
    }

    /// Responds to one host request from the request that owns the lease.
    ///
    /// `request_id` and `identity` are the lease's own values, taken from the
    /// validated frame and never from PHP. `deadline` is the request's
    /// deadline; the wait on the supervisor ends well before it.
    pub(crate) async fn respond(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
        request: HostRequestKind,
        deadline: Instant,
    ) -> HostDecision {
        match request {
            HostRequestKind::Status => self.status(),
            HostRequestKind::Drain => self.drain(response_bound(deadline)).await,
            HostRequestKind::RecycleWorker => {
                self.recycle(request_id, identity, response_bound(deadline))
                    .await
            }
        }
    }

    fn status(&self) -> HostDecision {
        match latest_snapshot(&self.inner.status) {
            Ok(snapshot) => HostDecision::Status(status_facts(&snapshot)),
            Err(unavailable) => match unavailable {
                HostSnapshotUnavailable::Closed { .. } => refused(HostRefusal::ShuttingDown),
                HostSnapshotUnavailable::Incomplete
                | HostSnapshotUnavailable::ForeignCursor
                | HostSnapshotUnavailable::Stale { .. }
                | HostSnapshotUnavailable::RevisionExhausted { .. } => deferred(HostDeferral::Busy),
            },
        }
    }

    async fn drain(&self, bound: Duration) -> HostDecision {
        let first = self.inner.drain.get_or_try_init(|| self.begin_drain());

        match timeout(bound, first).await {
            Ok(Ok(decision)) => *decision,
            Ok(Err(reason)) => deferred(reason),
            Err(_) => deferred(HostDeferral::TimedOut),
        }
    }

    /// Starts the host's graceful shutdown, or reports why it could not.
    ///
    /// `Ok` is a response worth remembering; `Err` is a deferral that leaves the
    /// cell empty. Nothing is changed on a deferral for a full control
    /// channel: the listener keeps accepting until the shutdown is queued.
    ///
    /// Only a running host is sent a shutdown. A host that is already draining
    /// returns `Accepted` and a host past draining returns `ShuttingDown`,
    /// without a command, so the operator's reason and deadlines are never
    /// replaced. A shutdown that begins between the read and the send is
    /// stopped by [`ShutdownScope::WhileRunning`] in the supervisor.
    async fn begin_drain(&self) -> Result<HostDecision, HostDeferral> {
        if let Ok(snapshot) = latest_snapshot(&self.inner.status) {
            match snapshot.phase() {
                ShutdownPhase::Running => {}
                ShutdownPhase::Draining => return Ok(HostDecision::Accepted),
                ShutdownPhase::Canceling | ShutdownPhase::Forced | ShutdownPhase::Stopped => {
                    return Ok(refused(HostRefusal::ShuttingDown));
                }
            }
        }

        let (Some(control), Some(listener_stop)) = (
            self.inner.control.upgrade(),
            self.inner.listener_stop.upgrade(),
        ) else {
            return Ok(refused(HostRefusal::ShuttingDown));
        };
        let grace = self.inner.grace;
        let Ok(request) = ShutdownRequest::graceful()
            .reason(DRAIN_REASON)
            .drain(grace)
            .deadline(grace.saturating_mul(2))
            .build()
        else {
            return Ok(refused(HostRefusal::Rejected));
        };

        if control.capacity() == 0 {
            return Err(HostDeferral::Busy);
        }

        Ok(
            match begin_shutdown(
                control,
                &listener_stop,
                request,
                ShutdownScope::WhileRunning,
            )
            .await
            {
                Ok(snapshot) => drain_decision(snapshot.phase),
                Err(RuntimeError::SupervisorClosed) => refused(HostRefusal::ShuttingDown),
                // The shutdown generation is exhausted; nothing else reaches here.
                Err(_) => refused(HostRefusal::Rejected),
            },
        )
    }

    async fn recycle(
        &self,
        request_id: u64,
        identity: WorkerIdentity,
        bound: Duration,
    ) -> HostDecision {
        let (result, response) = oneshot::channel();
        let command = ControlCommand::RecycleWorker {
            request_id,
            identity,
            result,
        };

        if let Err(decision) = self.send(command) {
            return decision;
        }

        match timeout(bound, response).await {
            Ok(Ok(decision)) => decision,
            Ok(Err(_)) => refused(HostRefusal::ShuttingDown),
            Err(_) => deferred(HostDeferral::TimedOut),
        }
    }

    /// Queues one command without waiting for channel capacity.
    ///
    /// The strong sender exists only for this call, so a port waiting on a
    /// response never keeps the control channel open.
    fn send(&self, command: ControlCommand) -> Result<(), HostDecision> {
        let Some(control) = self.inner.control.upgrade() else {
            return Err(refused(HostRefusal::ShuttingDown));
        };

        control.try_send(command).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => deferred(HostDeferral::Busy),
            mpsc::error::TrySendError::Closed(_) => refused(HostRefusal::ShuttingDown),
        })
    }
}

/// Aborts a handler's task when the call that spawned it is dropped.
struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn response_bound(deadline: Instant) -> Duration {
    RESPONSE_BOUND.min(deadline.saturating_duration_since(Instant::now()) / 2)
}

fn refused(reason: HostRefusal) -> HostDecision {
    HostDecision::Refused { reason }
}

fn deferred(reason: HostDeferral) -> HostDecision {
    HostDecision::Deferred { reason }
}

/// Maps the phase a drain left the host in to its response.
///
/// `Draining` is the only phase a drain can accept: the host is now draining
/// on this request's behalf or already was. Every later phase means shutdown
/// has moved past a drain, so there is nothing left for the request to start.
fn drain_decision(phase: ShutdownPhase) -> HostDecision {
    match phase {
        ShutdownPhase::Draining => HostDecision::Accepted,
        ShutdownPhase::Canceling | ShutdownPhase::Forced | ShutdownPhase::Stopped => {
            refused(HostRefusal::ShuttingDown)
        }
        ShutdownPhase::Running => refused(HostRefusal::Rejected),
    }
}

fn host_phase(phase: ShutdownPhase) -> HostPhase {
    match phase {
        ShutdownPhase::Running => HostPhase::Running,
        ShutdownPhase::Draining => HostPhase::Draining,
        ShutdownPhase::Canceling => HostPhase::Canceling,
        ShutdownPhase::Forced => HostPhase::Forced,
        ShutdownPhase::Stopped => HostPhase::Stopped,
    }
}

/// Projects a snapshot onto the facts PHP may see.
///
/// Carries the phase, whether work is admitted, the queue depth, worker counts
/// by state, and the background failure count. The snapshot's cursor and each
/// worker's slot, generation, process id, and request counters stay behind.
fn status_facts(snapshot: &HostSnapshot) -> HostStatusFacts {
    let mut workers = HostWorkerCounts::default();

    for worker in snapshot.workers() {
        let count = match worker.state {
            WorkerState::Starting | WorkerState::Retrying => &mut workers.starting,
            WorkerState::Idle => &mut workers.idle,
            WorkerState::Leased => &mut workers.leased,
            WorkerState::Draining => &mut workers.draining,
            WorkerState::Stopping => &mut workers.stopping,
            WorkerState::Unavailable => &mut workers.unavailable,
            WorkerState::Dead => &mut workers.dead,
        };

        *count = count.saturating_add(1);
    }

    HostStatusFacts {
        phase: host_phase(snapshot.phase()),
        admits_work: snapshot.admits_work(),
        queued: u32::try_from(snapshot.queued()).unwrap_or(u32::MAX),
        workers,
        background_failures: u32::try_from(snapshot.background_failures()).unwrap_or(u32::MAX),
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use super::*;
    use crate::ShutdownError;
    use crate::ShutdownSnapshot;
    use crate::WorkerStatus;
    use crate::host::ListenerStopReason;
    use crate::status::HostSnapshotOrigin;

    const GRACE: Duration = Duration::from_millis(400);

    fn identity() -> WorkerIdentity {
        WorkerIdentity::new(3, NonZeroU64::new(9).expect("generation"), NonZeroU32::MIN)
    }

    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn worker(slot_id: u32, state: WorkerState) -> WorkerStatus {
        WorkerStatus {
            slot_id,
            generation: NonZeroU64::new(7).expect("generation"),
            pid: Some(4242),
            state,
            request_count: 11,
            last_request_id: Some(5),
            children_ready_at_start: 0,
        }
    }

    fn snapshot(
        phase: ShutdownPhase,
        workers: Vec<WorkerStatus>,
        queued: usize,
        background_failures: u64,
    ) -> HostSnapshotPublication {
        HostSnapshotPublication::Snapshot(Arc::new(HostSnapshot::new(
            HostSnapshotOrigin::allocate().initial_cursor(),
            phase,
            workers,
            queued,
            background_failures,
        )))
    }

    struct Harness {
        port: HostRequestPort,
        control: Option<mpsc::Sender<ControlCommand>>,
        commands: mpsc::Receiver<ControlCommand>,
        listener_stop: Arc<Mutex<Option<ListenerStop>>>,
        status: watch::Sender<HostSnapshotPublication>,
    }

    fn harness(capacity: usize, grace: Duration) -> Harness {
        let (control, commands) = mpsc::channel(capacity);
        let listener_stop = Arc::new(Mutex::new(None));
        let (status, status_rx) = watch::channel(snapshot(ShutdownPhase::Running, vec![], 0, 0));
        let port = HostRequestPort::new(
            &control,
            &listener_stop,
            status_rx,
            grace,
            HostCalls::default(),
        );

        Harness {
            port,
            control: Some(control),
            commands,
            listener_stop,
            status,
        }
    }

    fn drain_snapshot(phase: ShutdownPhase) -> ShutdownSnapshot {
        ShutdownSnapshot {
            revision: 1,
            phase,
            reason: Some(DRAIN_REASON.to_string()),
            soft_deadline: Some(GRACE),
            hard_deadline: Some(GRACE * 2),
        }
    }

    /// Responds to every shutdown request with `phase` and counts them.
    fn shutdown_supervisor(
        mut commands: mpsc::Receiver<ControlCommand>,
        phase: ShutdownPhase,
    ) -> tokio::task::JoinHandle<Vec<ShutdownRequest>> {
        tokio::spawn(async move {
            let mut requests = Vec::new();

            while let Some(command) = commands.recv().await {
                if let ControlCommand::RequestShutdown {
                    request,
                    scope,
                    result,
                } = command
                {
                    assert_eq!(
                        scope,
                        ShutdownScope::WhileRunning,
                        "a drain from PHP never tightens a shutdown that has begun"
                    );
                    requests.push(request);
                    let _ = result.send(Ok(drain_snapshot(phase)));
                }
            }

            requests
        })
    }

    #[test]
    fn a_status_answer_carries_only_the_allowed_facts() {
        let facts = status_facts(
            match snapshot(
                ShutdownPhase::Draining,
                vec![
                    worker(0, WorkerState::Starting),
                    worker(8, WorkerState::Retrying),
                    worker(1, WorkerState::Idle),
                    worker(2, WorkerState::Leased),
                    worker(3, WorkerState::Leased),
                    worker(4, WorkerState::Draining),
                    worker(5, WorkerState::Stopping),
                    worker(6, WorkerState::Unavailable),
                    worker(7, WorkerState::Dead),
                ],
                4,
                2,
            ) {
                HostSnapshotPublication::Snapshot(snapshot) => snapshot,
                HostSnapshotPublication::Unavailable(_) => unreachable!("a snapshot was built"),
            }
            .as_ref(),
        );

        let mut workers = HostWorkerCounts::default();
        workers.starting = 2;
        workers.idle = 1;
        workers.leased = 2;
        workers.draining = 1;
        workers.stopping = 1;
        workers.unavailable = 1;
        workers.dead = 1;

        assert_eq!(
            facts,
            HostStatusFacts {
                phase: HostPhase::Draining,
                admits_work: false,
                queued: 4,
                workers,
                background_failures: 2,
            }
        );

        let encoded = serde_json::to_value(HostDecision::Status(facts)).expect("encoded status");
        let keys = encoded
            .as_object()
            .expect("status object")
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();

        assert_eq!(
            keys,
            std::collections::BTreeSet::from([
                "admits_work",
                "background_failures",
                "outcome",
                "phase",
                "queued",
                "workers",
            ])
        );

        let text = encoded.to_string();

        for leaked in [
            "pid",
            "generation",
            "slot",
            "cursor",
            "request_count",
            "4242",
        ] {
            assert!(!text.contains(leaked), "status leaked {leaked}: {text}");
        }
    }

    #[test]
    fn the_status_counts_saturate_instead_of_wrapping() {
        let HostSnapshotPublication::Snapshot(snapshot) =
            snapshot(ShutdownPhase::Running, vec![], usize::MAX, u64::MAX)
        else {
            unreachable!("a snapshot was built");
        };
        let facts = status_facts(&snapshot);

        assert_eq!(facts.queued, u32::MAX);
        assert_eq!(facts.background_failures, u32::MAX);
        assert!(facts.admits_work);
    }

    /// The protocol's stable phase names are the host's own, so PHP and the
    /// host's status document never disagree about a spelling.
    #[test]
    fn every_phase_name_matches_the_hosts_own() {
        for phase in [
            ShutdownPhase::Running,
            ShutdownPhase::Draining,
            ShutdownPhase::Canceling,
            ShutdownPhase::Forced,
            ShutdownPhase::Stopped,
        ] {
            assert_eq!(host_phase(phase).code(), phase.as_str());
        }
    }

    #[test]
    fn a_drain_is_accepted_only_while_the_host_is_draining() {
        assert_eq!(
            drain_decision(ShutdownPhase::Draining),
            HostDecision::Accepted
        );

        for phase in [
            ShutdownPhase::Canceling,
            ShutdownPhase::Forced,
            ShutdownPhase::Stopped,
        ] {
            assert_eq!(drain_decision(phase), refused(HostRefusal::ShuttingDown));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_is_bounded_by_half_the_remaining_request_time() {
        let now = Instant::now();

        assert_eq!(
            response_bound(now + Duration::from_secs(60)),
            RESPONSE_BOUND
        );
        assert_eq!(
            response_bound(now + Duration::from_millis(600)),
            Duration::from_millis(300)
        );
        assert_eq!(response_bound(now), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn status_reads_the_latest_snapshot_without_the_supervisor() {
        let harness = harness(1, GRACE);

        harness.status.send_replace(snapshot(
            ShutdownPhase::Running,
            vec![worker(0, WorkerState::Leased)],
            0,
            0,
        ));

        let decision = harness
            .port
            .respond(1, identity(), HostRequestKind::Status, far_deadline())
            .await;

        assert!(matches!(
            decision,
            HostDecision::Status(HostStatusFacts {
                phase: HostPhase::Running,
                admits_work: true,
                workers: HostWorkerCounts { leased: 1, .. },
                ..
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn status_is_refused_once_the_producer_closed_and_deferred_before_the_first() {
        let harness = harness(1, GRACE);
        let port = harness.port.clone();

        harness
            .status
            .send_replace(HostSnapshotPublication::Unavailable(
                HostSnapshotUnavailable::Incomplete,
            ));

        assert_eq!(
            port.respond(1, identity(), HostRequestKind::Status, far_deadline())
                .await,
            deferred(HostDeferral::Busy)
        );

        drop(harness.status);

        assert_eq!(
            port.respond(1, identity(), HostRequestKind::Status, far_deadline())
                .await,
            refused(HostRefusal::ShuttingDown)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_repeat_drain_sends_one_command_and_returns_the_first_outcome() {
        let mut harness = harness(4, GRACE);
        let supervisor = shutdown_supervisor(
            std::mem::replace(&mut harness.commands, mpsc::channel(1).1),
            ShutdownPhase::Draining,
        );

        for _ in 0..3 {
            assert_eq!(
                harness
                    .port
                    .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                    .await,
                HostDecision::Accepted
            );
        }

        drop(harness.control.take());
        drop(harness.port);
        drop(harness.listener_stop);

        let requests = supervisor.await.expect("supervisor task");

        assert_eq!(
            requests.len(),
            1,
            "the repeats were returned from the cache"
        );
        assert_eq!(
            requests[0],
            ShutdownRequest::graceful()
                .reason(DRAIN_REASON)
                .drain(GRACE)
                .deadline(GRACE * 2)
                .build()
                .expect("ordered deadlines"),
            "soft is the grace and hard is twice it"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_zero_grace_drain_asks_for_an_immediate_cancel() {
        let mut harness = harness(4, Duration::ZERO);
        let supervisor = shutdown_supervisor(
            std::mem::replace(&mut harness.commands, mpsc::channel(1).1),
            ShutdownPhase::Draining,
        );

        harness
            .port
            .respond(1, identity(), HostRequestKind::Drain, far_deadline())
            .await;
        drop(harness.control.take());
        drop(harness.port);
        drop(harness.listener_stop);

        let requests = supervisor.await.expect("supervisor task");

        assert_eq!(
            requests,
            [ShutdownRequest::graceful()
                .reason(DRAIN_REASON)
                .drain(Duration::ZERO)
                .deadline(Duration::ZERO)
                .build()
                .expect("ordered deadlines")]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_that_times_out_is_deferred_and_not_remembered() {
        let mut harness = harness(4, GRACE);
        let started = Instant::now();

        assert_eq!(
            harness
                .port
                .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                .await,
            deferred(HostDeferral::TimedOut)
        );
        assert_eq!(started.elapsed(), RESPONSE_BOUND);
        assert!(
            matches!(
                harness.commands.try_recv(),
                Ok(ControlCommand::RequestShutdown { .. })
            ),
            "the command was queued and is left for the supervisor"
        );

        let supervisor = shutdown_supervisor(
            std::mem::replace(&mut harness.commands, mpsc::channel(1).1),
            ShutdownPhase::Draining,
        );

        assert_eq!(
            harness
                .port
                .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                .await,
            HostDecision::Accepted,
            "the timeout was not cached"
        );
        assert_eq!(
            harness
                .port
                .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                .await,
            HostDecision::Accepted
        );
        drop(harness.control.take());
        drop(harness.port);
        drop(harness.listener_stop);

        assert_eq!(
            supervisor.await.expect("supervisor task").len(),
            1,
            "the accepted response is now remembered"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_control_channel_defers_as_busy_and_leaves_the_listener_running() {
        let mut harness = harness(1, GRACE);
        let (listener, mut listener_stopped) = oneshot::channel();
        let (supervisor, _supervisor_stopped) = oneshot::channel();

        *harness.listener_stop.lock().expect("listener stop") = Some(ListenerStop {
            listener,
            supervisor,
        });
        harness
            .control
            .as_ref()
            .expect("strong sender")
            .try_send(ControlCommand::WaitStopped(oneshot::channel().0))
            .expect("fill the channel");

        for request in [HostRequestKind::Drain, HostRequestKind::RecycleWorker] {
            assert_eq!(
                harness
                    .port
                    .respond(1, identity(), request, far_deadline())
                    .await,
                deferred(HostDeferral::Busy),
                "{request:?}"
            );
        }

        assert!(
            listener_stopped.try_recv().is_err(),
            "a deferred drain has not stopped the listener"
        );

        harness.commands.recv().await.expect("filled command");
        let supervisor = shutdown_supervisor(
            std::mem::replace(&mut harness.commands, mpsc::channel(1).1),
            ShutdownPhase::Draining,
        );

        assert_eq!(
            harness
                .port
                .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                .await,
            HostDecision::Accepted,
            "a busy deferral was not cached"
        );
        assert!(
            listener_stopped.await.is_ok(),
            "the accepted drain stops the listener"
        );
        drop(harness.control.take());
        drop(harness.port);
        drop(harness.listener_stop);
        supervisor.await.expect("supervisor task");
    }

    /// The port must not be what keeps the supervisor's control channel open.
    /// The supervisor forces cleanup when every strong sender is gone, and a
    /// request that holds the port is exactly what is queued or running then.
    #[tokio::test(start_paused = true)]
    async fn the_port_does_not_keep_the_control_channel_open() {
        let mut harness = harness(1, GRACE);

        drop(harness.control.take());

        assert!(
            tokio::time::timeout(Duration::from_secs(1), harness.commands.recv())
                .await
                .is_ok_and(|command| command.is_none()),
            "the channel did not close while the port is alive"
        );
        assert_eq!(
            harness
                .port
                .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                .await,
            refused(HostRefusal::ShuttingDown)
        );
        assert_eq!(
            harness
                .port
                .respond(
                    1,
                    identity(),
                    HostRequestKind::RecycleWorker,
                    far_deadline()
                )
                .await,
            refused(HostRefusal::ShuttingDown)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_recycle_holds_no_strong_sender() {
        let mut harness = harness(2, GRACE);
        let port = harness.port.clone();
        let asked = tokio::spawn(async move {
            port.respond(
                5,
                identity(),
                HostRequestKind::RecycleWorker,
                Instant::now() + Duration::from_secs(60),
            )
            .await
        });
        let Some(ControlCommand::RecycleWorker { result, .. }) = harness.commands.recv().await
        else {
            panic!("the recycle command was not queued");
        };

        drop(harness.control.take());

        assert!(
            tokio::time::timeout(Duration::from_millis(1), harness.commands.recv())
                .await
                .is_ok_and(|command| command.is_none()),
            "the port waiting for its response kept a strong sender alive"
        );

        result.send(HostDecision::Accepted).expect("waiting port");

        assert_eq!(asked.await.expect("recycle task"), HostDecision::Accepted);
    }

    #[tokio::test(start_paused = true)]
    async fn a_recycle_carries_the_leases_own_identity_and_returns_the_reducers_response() {
        let mut harness = harness(2, GRACE);
        let port = harness.port.clone();
        let asked = tokio::spawn(async move {
            port.respond(
                5,
                identity(),
                HostRequestKind::RecycleWorker,
                Instant::now() + Duration::from_secs(60),
            )
            .await
        });
        let Some(ControlCommand::RecycleWorker {
            request_id,
            identity: named,
            result,
        }) = harness.commands.recv().await
        else {
            panic!("the recycle command was not queued");
        };

        assert_eq!(request_id, 5);
        assert_eq!(named, identity());

        result
            .send(refused(HostRefusal::StaleIdentity))
            .expect("waiting port");

        assert_eq!(
            asked.await.expect("recycle task"),
            refused(HostRefusal::StaleIdentity)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_recycle_the_reducer_never_responds_is_deferred_and_one_that_is_dropped_is_refused() {
        let mut harness = harness(2, GRACE);
        let started = Instant::now();

        assert_eq!(
            harness
                .port
                .respond(
                    1,
                    identity(),
                    HostRequestKind::RecycleWorker,
                    far_deadline()
                )
                .await,
            deferred(HostDeferral::TimedOut)
        );
        assert_eq!(started.elapsed(), RESPONSE_BOUND);

        let Some(ControlCommand::RecycleWorker { result, .. }) = harness.commands.recv().await
        else {
            panic!("the first recycle command was queued");
        };

        drop(result);

        let port = harness.port.clone();
        let asked = tokio::spawn(async move {
            port.respond(
                1,
                identity(),
                HostRequestKind::RecycleWorker,
                Instant::now() + Duration::from_secs(60),
            )
            .await
        });
        let Some(ControlCommand::RecycleWorker { result, .. }) = harness.commands.recv().await
        else {
            panic!("the second recycle command was queued");
        };

        drop(result);

        assert_eq!(
            asked.await.expect("recycle task"),
            refused(HostRefusal::ShuttingDown)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_is_mapped_from_the_phase_the_supervisor_reports() {
        for (phase, expected) in [
            (ShutdownPhase::Draining, HostDecision::Accepted),
            (ShutdownPhase::Canceling, refused(HostRefusal::ShuttingDown)),
            (ShutdownPhase::Forced, refused(HostRefusal::ShuttingDown)),
            (ShutdownPhase::Stopped, refused(HostRefusal::ShuttingDown)),
        ] {
            let mut harness = harness(2, GRACE);
            let supervisor = shutdown_supervisor(
                std::mem::replace(&mut harness.commands, mpsc::channel(1).1),
                phase,
            );

            assert_eq!(
                harness
                    .port
                    .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                    .await,
                expected,
                "{phase:?}"
            );
            drop(harness.control.take());
            drop(harness.port);
            drop(harness.listener_stop);
            supervisor.await.expect("supervisor task");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_exhausted_shutdown_generation_is_rejected_and_a_closed_supervisor_is_shutting_down()
    {
        let mut harness = harness(2, GRACE);
        let port = harness.port.clone();
        let asked = tokio::spawn(async move {
            port.respond(
                1,
                identity(),
                HostRequestKind::Drain,
                Instant::now() + Duration::from_secs(60),
            )
            .await
        });
        let Some(ControlCommand::RequestShutdown { result, .. }) = harness.commands.recv().await
        else {
            panic!("the drain was not queued");
        };

        result
            .send(Err(RuntimeError::Shutdown(
                ShutdownError::RevisionExhausted,
            )))
            .expect("waiting drain");

        assert_eq!(
            asked.await.expect("drain task"),
            refused(HostRefusal::Rejected)
        );

        let mut harness = self::harness(2, GRACE);
        let port = harness.port.clone();
        let asked = tokio::spawn(async move {
            port.respond(
                1,
                identity(),
                HostRequestKind::Drain,
                Instant::now() + Duration::from_secs(60),
            )
            .await
        });
        let Some(ControlCommand::RequestShutdown { result, .. }) = harness.commands.recv().await
        else {
            panic!("the drain was not queued");
        };

        drop(result);

        assert_eq!(
            asked.await.expect("drain task"),
            refused(HostRefusal::ShuttingDown)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_stops_the_listener_with_the_control_reason() {
        let mut harness = harness(2, GRACE);
        let (listener, listener_stopped) = oneshot::channel();
        let (supervisor, supervisor_stopped) = oneshot::channel();

        *harness.listener_stop.lock().expect("listener stop") = Some(ListenerStop {
            listener,
            supervisor,
        });
        let responder = shutdown_supervisor(
            std::mem::replace(&mut harness.commands, mpsc::channel(1).1),
            ShutdownPhase::Draining,
        );

        assert_eq!(
            harness
                .port
                .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                .await,
            HostDecision::Accepted
        );
        assert!(listener_stopped.await.is_ok());
        assert_eq!(
            supervisor_stopped.await.expect("supervisor stop"),
            ListenerStopReason::Control
        );
        drop(harness.control.take());
        drop(harness.port);
        drop(harness.listener_stop);
        responder.await.expect("supervisor task");
    }

    /// A drain that finds the host already shutting down receives a response from the
    /// published phase. No command is sent, so the operator's reason and
    /// deadlines are untouched and the listener is not stopped a second time.
    #[tokio::test(start_paused = true)]
    async fn a_drain_during_an_operators_graceful_shutdown_is_accepted_without_a_command() {
        let mut harness = harness(4, GRACE);
        let (listener, mut listener_stopped) = oneshot::channel();
        let (supervisor, _supervisor_stopped) = oneshot::channel();

        *harness.listener_stop.lock().expect("listener stop") = Some(ListenerStop {
            listener,
            supervisor,
        });
        harness
            .status
            .send_replace(snapshot(ShutdownPhase::Draining, vec![], 0, 0));

        assert_eq!(
            harness
                .port
                .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                .await,
            HostDecision::Accepted
        );
        assert!(
            matches!(
                harness.commands.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "no shutdown command was sent"
        );
        assert!(
            listener_stopped.try_recv().is_err(),
            "the drain left the listener stop to the operator's request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_after_cancellation_began_is_refused_without_a_command() {
        for phase in [
            ShutdownPhase::Canceling,
            ShutdownPhase::Forced,
            ShutdownPhase::Stopped,
        ] {
            let mut harness = harness(4, GRACE);

            harness.status.send_replace(snapshot(phase, vec![], 0, 0));

            assert_eq!(
                harness
                    .port
                    .respond(1, identity(), HostRequestKind::Drain, far_deadline())
                    .await,
                refused(HostRefusal::ShuttingDown),
                "{phase:?}"
            );
            assert!(
                matches!(
                    harness.commands.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ),
                "no shutdown command was sent in {phase:?}"
            );
        }
    }

    /// Sets its flag when the handler's future is dropped, finished or not.
    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn calls() -> Result<(HostCalls, Arc<std::sync::atomic::AtomicBool>), crate::HostCallNameError>
    {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut calls = HostCalls::default();
        let held = Arc::clone(&dropped);

        calls.register("reverse", |call: HostCall| async move {
            let mut bytes = call.payload().to_vec();

            bytes.reverse();
            bytes.extend_from_slice(&call.request_id().to_be_bytes());

            Ok(Bytes::from(bytes))
        })?;
        calls.register("fails", |_| async { Err("bad input".to_string()) })?;
        calls.register("panics", |_| async { panic!("the handler broke") })?;
        calls.register("panics-first", |call: HostCall| {
            assert_eq!(call.request_id(), 0, "the handler broke before its future");

            async { Ok(Bytes::new()) }
        })?;
        calls.register("oversized", |_| async {
            Ok(Bytes::from(vec![
                0;
                ripht_php_protocol::HOST_CALL_PAYLOAD_LIMIT
                    + 1
            ]))
        })?;
        calls.register("hold", move |_| {
            let flag = DropFlag(Arc::clone(&held));

            async move {
                let _flag = flag;

                tokio::time::sleep(Duration::from_secs(3_600)).await;

                Ok(Bytes::new())
            }
        })?;

        Ok((calls, dropped))
    }

    /// A port over `calls()` whose host reports `phase`, the flag the `hold`
    /// handler sets when it is dropped, and the status sender, which must
    /// outlive the port: a closed status channel is a stopped host.
    fn call_port(
        phase: ShutdownPhase,
    ) -> (
        HostRequestPort,
        Arc<std::sync::atomic::AtomicBool>,
        watch::Sender<HostSnapshotPublication>,
    ) {
        let (control, _commands) = mpsc::channel(1);
        let listener_stop = Arc::new(Mutex::new(None));
        let (status_tx, status) = watch::channel(snapshot(phase, vec![], 0, 0));
        let (calls, dropped) = calls().expect("callable names");

        (
            HostRequestPort::new(&control, &listener_stop, status, GRACE, calls),
            dropped,
            status_tx,
        )
    }

    async fn wait_for(flag: &std::sync::atomic::AtomicBool) {
        for _ in 0..100 {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }

            tokio::task::yield_now().await;
        }

        panic!("the handler was not dropped");
    }

    fn reason(result: &HostCallResult) -> Option<HostCallFailure> {
        match result {
            HostCallResult::Failed { reason, .. } => Some(*reason),
            HostCallResult::Ok { .. } => None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_runs_the_named_handler_on_the_payload_and_request() {
        let (port, _, _status) = call_port(ShutdownPhase::Running);
        let result = port
            .call(7, "reverse", vec![1, 2, 3], GRACE, far_deadline())
            .await;
        let mut expected = vec![3, 2, 1];

        expected.extend_from_slice(&7_u64.to_be_bytes());

        assert_eq!(result, HostCallResult::Ok { payload: expected });
    }

    #[tokio::test(start_paused = true)]
    async fn an_error_a_panic_an_unknown_name_and_an_oversized_reply_name_their_reason() {
        let (port, _, _status) = call_port(ShutdownPhase::Running);
        let call = |name| port.call(7, name, Vec::new(), GRACE, far_deadline());

        assert_eq!(
            call("fails").await,
            HostCallResult::failed(HostCallFailure::HandlerFailed, "bad input")
        );
        assert_eq!(
            call("panics").await,
            HostCallResult::failed(HostCallFailure::HandlerPanicked, "the handler broke")
        );
        assert!(matches!(
            call("panics-first").await,
            HostCallResult::Failed {
                reason: HostCallFailure::HandlerPanicked,
                message,
            } if message.contains("the handler broke before its future")
        ));
        assert!(matches!(call("reverse").await, HostCallResult::Ok { .. }));
        assert_eq!(
            reason(&call("missing").await),
            Some(HostCallFailure::UnknownCall)
        );
        assert_eq!(
            reason(&call("oversized").await),
            Some(HostCallFailure::PayloadTooLarge)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_calls_wait_ends_the_handler_as_a_timeout() {
        let (port, dropped, _status) = call_port(ShutdownPhase::Running);
        let started = Instant::now();
        let result = port
            .call(
                7,
                "hold",
                Vec::new(),
                Duration::from_millis(500),
                far_deadline(),
            )
            .await;

        assert_eq!(reason(&result), Some(HostCallFailure::Timeout));
        assert_eq!(started.elapsed(), Duration::from_millis(500));
        wait_for(&dropped).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_earlier_request_deadline_ends_the_handler_as_deadline_exceeded() {
        let (port, dropped, _status) = call_port(ShutdownPhase::Running);
        let deadline = Instant::now() + Duration::from_millis(200);
        let result = port
            .call(7, "hold", Vec::new(), Duration::from_secs(5), deadline)
            .await;

        assert_eq!(reason(&result), Some(HostCallFailure::DeadlineExceeded));
        wait_for(&dropped).await;
    }

    /// A request that stops waiting drops the call, and the handler with it.
    #[tokio::test(start_paused = true)]
    async fn dropping_the_call_aborts_the_handler() {
        let (port, dropped, _status) = call_port(ShutdownPhase::Running);
        let call = port.call(
            7,
            "hold",
            Vec::new(),
            Duration::from_secs(5),
            far_deadline(),
        );

        assert!(
            tokio::time::timeout(Duration::from_millis(50), call)
                .await
                .is_err()
        );
        wait_for(&dropped).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopping_host_refuses_calls_and_a_draining_one_runs_them() {
        for phase in [
            ShutdownPhase::Canceling,
            ShutdownPhase::Forced,
            ShutdownPhase::Stopped,
        ] {
            let (port, _, _status) = call_port(phase);

            assert_eq!(
                reason(
                    &port
                        .call(7, "reverse", Vec::new(), GRACE, far_deadline())
                        .await
                ),
                Some(HostCallFailure::ShuttingDown),
                "{phase:?}"
            );
        }

        let (port, _, _status) = call_port(ShutdownPhase::Draining);

        assert_eq!(
            reason(
                &port
                    .call(7, "reverse", Vec::new(), GRACE, far_deadline())
                    .await
            ),
            None
        );
    }
}
