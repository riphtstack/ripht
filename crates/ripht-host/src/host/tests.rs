use std::future::Future;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use tempfile::TempDir;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{mpsc, watch};

use super::{
    AdmissionCapacity, Drain, HostControl, HostRuntime, MaintenanceWake, PhpResponseEvent,
    RuntimeAdapter, Work, reserve_admission,
};
use crate::host_call::HostCalls;
use crate::status::{HostSnapshotOrigin, HostSnapshotPublication};
use crate::traced_slots::TraceSample;
use crate::{
    HostSnapshot, ResolverConfig, RuntimeError, ServeResolver, ShutdownPhase, ShutdownRequest,
    WorkerState, WorkerStatus, fact_channel,
};
use ripht_php_protocol::{
    FrameBytes, ProtocolError, TraceSelectionRefusal, WorkerIdentity, WorkerInputFrame,
    WorkerResponseFrame,
};

struct PayloadAdapter(Vec<u8>);

/// A payload that is only bytes.
#[derive(Serialize)]
struct Upload {
    #[serde(skip)]
    content: Vec<u8>,
}

impl FrameBytes for Upload {
    fn bytes(&self) -> &[u8] {
        &self.content
    }

    fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        Some(&mut self.content)
    }
}

impl RuntimeAdapter<()> for PayloadAdapter {
    type Payload = Upload;
    type Response = ();

    fn project(&mut self, (): ()) -> Result<Self::Payload, RuntimeError> {
        Ok(Upload {
            content: std::mem::take(&mut self.0),
        })
    }

    fn emit(&mut self, _event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

fn assert_status_unchanged(actual: &HostSnapshotPublication, expected: &HostSnapshotPublication) {
    assert_eq!(actual, expected);
}

#[test]
fn a_frame_meant_for_the_worker_transport_is_no_response_event() {
    let refused = WorkerResponseFrame::TraceSelectionRefused {
        request_id: 1,
        identity: WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN),
        revision: 3,
        refusal: TraceSelectionRefusal::ObserverNotRegistered,
    };

    assert!(matches!(
        PhpResponseEvent::from_frame(&refused),
        Err(ProtocolError::UnsupportedFrame { .. })
    ));
}

#[test]
fn unavailable_worker_reduces_capacity_before_released_permits_can_be_reused() {
    let capacity = AdmissionCapacity::new(3);
    let first = capacity.try_acquire().expect("first permit");
    let second = capacity.try_acquire().expect("second permit");
    let third = capacity.try_acquire().expect("third permit");

    capacity.reconcile(1);
    drop(first);
    assert!(matches!(
        capacity.try_acquire(),
        Err(RuntimeError::Admission(crate::AdmissionError::QueueFull))
    ));
    drop(second);
    let replacement = capacity.try_acquire().expect("adjusted capacity");
    drop(third);
    drop(replacement);
}

#[test]
fn request_deadline_overflow_releases_admission_permit() {
    let capacity = AdmissionCapacity::new(1);
    let drain = Drain::new(MaintenanceWake::channel().0);
    let arrival = drain.arrive().expect("arrival");

    assert!(matches!(
        reserve_admission(arrival, &capacity, Duration::MAX),
        Err(RuntimeError::DeadlineOverflow(crate::TimeoutPhase::Request))
    ));
    assert!(capacity.try_acquire().is_ok());
}

/// Records, at the moment the listener's stop wakes it, the stop reason the
/// server task would read.
struct ListenerWake {
    supervisor: std::sync::Mutex<tokio::sync::oneshot::Receiver<super::ListenerStopReason>>,
    seen: std::sync::Mutex<Option<Result<super::ListenerStopReason, TryRecvError>>>,
}

impl std::task::Wake for ListenerWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let reason = self
            .supervisor
            .lock()
            .expect("supervisor receiver")
            .try_recv();

        *self.seen.lock().expect("seen reason") = Some(reason);
    }
}

/// The server task reads a listener that ends before a stop reason arrived as
/// a failed listener, so the reason is delivered before the listener stops.
#[test]
fn a_stopped_listener_finds_its_stop_reason_delivered() {
    let (listener, mut listener_stopped) = tokio::sync::oneshot::channel();
    let (supervisor, supervisor_stopped) = tokio::sync::oneshot::channel();
    let stop = std::sync::Mutex::new(Some(super::ListenerStop {
        listener,
        supervisor,
    }));
    let wake = Arc::new(ListenerWake {
        supervisor: std::sync::Mutex::new(supervisor_stopped),
        seen: std::sync::Mutex::new(None),
    });
    let waker = std::task::Waker::from(Arc::clone(&wake));

    assert!(
        std::pin::Pin::new(&mut listener_stopped)
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending()
    );

    super::stop_listener(&stop, super::ListenerStopReason::Control);

    assert_eq!(
        *wake.seen.lock().expect("seen reason"),
        Some(Ok(super::ListenerStopReason::Control))
    );
}

#[test]
fn only_a_client_that_leaves_early_wakes_the_supervisor() {
    for left_early in [true, false] {
        let (maintenance, mut wakes) = MaintenanceWake::channel();
        let (sender, receiver) = mpsc::channel(1);
        let frames = super::ResponseFrames {
            receiver,
            maintenance,
        };
        let worker = left_early.then_some(sender);

        drop(frames);

        assert_eq!(worker.is_some_and(|worker| worker.is_closed()), left_early);
        assert_eq!(wakes.try_recv().is_ok(), left_early);
    }
}

#[tokio::test]
async fn canceled_shutdown_caller_cannot_cancel_delivery() {
    let initial_status = HostSnapshotPublication::Snapshot(Arc::new(HostSnapshot::new(
        HostSnapshotOrigin::allocate().initial_cursor(),
        ShutdownPhase::Running,
        Vec::new(),
        0,
        0,
    )));
    let (_status_tx, status) = watch::channel(initial_status);
    let (control_tx, mut control_rx) = mpsc::channel(1);
    let (blocked_tx, _blocked_rx) = tokio::sync::oneshot::channel();
    control_tx
        .try_send(super::ControlCommand::WaitStopped(blocked_tx))
        .expect("saturate control mailbox");
    let facts = fact_channel(NonZeroUsize::MIN)
        .expect("test fact channel")
        .0;
    let control = HostControl {
        control: control_tx,
        status,
        facts,
        listener_stop: Arc::new(std::sync::Mutex::new(None)),
        streams: crate::stream::StreamHub::new(MaintenanceWake::channel().0),
        drain: Drain::new(MaintenanceWake::channel().0),
    };
    let (listener_stop, listener_stopped) = tokio::sync::oneshot::channel();
    let (supervisor_stop, supervisor_stopped) = tokio::sync::oneshot::channel();
    control.attach_listener_stop(listener_stop, supervisor_stop);
    let caller = tokio::spawn({
        let control = control.clone();
        async move {
            control
                .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
                .await
        }
    });

    assert_eq!(
        supervisor_stopped.await.expect("supervisor stop"),
        super::ListenerStopReason::Control
    );
    listener_stopped.await.expect("listener stop");
    caller.abort();
    let _ = caller.await;
    assert!(matches!(
        control_rx.recv().await,
        Some(super::ControlCommand::WaitStopped(_))
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(20), control_rx.recv()).await,
        Ok(Some(super::ControlCommand::RequestShutdown { .. }))
    ));
}

#[tokio::test]
async fn encoded_request_size_is_rejected_before_queue_or_worker_use() {
    let temp = TempDir::new().expect("temporary project");
    let public = temp.path().join("public");
    std::fs::create_dir(&public).expect("public directory");
    std::fs::write(public.join("index.php"), "<?php").expect("entry script");
    let resolver = ServeResolver::new(temp.path(), &ResolverConfig::default()).expect("resolver");
    let worker = WorkerStatus {
        slot_id: 0,
        generation: NonZeroU64::new(7).expect("generation"),
        pid: Some(42),
        state: WorkerState::Idle,
        request_count: 3,
        last_request_id: Some(11),
        children_ready_at_start: 2,
    };
    let initial_status = HostSnapshotPublication::Snapshot(Arc::new(HostSnapshot::new(
        HostSnapshotOrigin::allocate().initial_cursor(),
        ShutdownPhase::Running,
        vec![worker],
        0,
        0,
    )));
    let (status_tx, status) = watch::channel(initial_status.clone());
    let (admission, mut admission_rx) = mpsc::unbounded_channel();
    let (maintenance, _maintenance_rx) = MaintenanceWake::channel();
    let background_failures = super::BackgroundFailures::new(maintenance.clone());
    let (control, _control_rx) = mpsc::channel(1);
    let facts = fact_channel(NonZeroUsize::MIN)
        .expect("test fact channel")
        .0;
    let capacity = AdmissionCapacity::new(1);
    let frame_limit = serde_json::to_vec(&WorkerInputFrame::request(
        u64::MAX,
        WorkerIdentity::new(u32::MAX, NonZeroU64::MAX, std::num::NonZeroU32::MAX),
        Some(Duration::from_nanos(u64::MAX)),
        &Upload {
            content: Vec::new(),
        },
    ))
    .expect("empty maximum request envelope")
    .len();
    let server_control = HostControl {
        control,
        status,
        facts,
        listener_stop: Arc::new(std::sync::Mutex::new(None)),
        streams: crate::stream::StreamHub::new(MaintenanceWake::channel().0),
        drain: Drain::new(MaintenanceWake::channel().0),
    };
    let host_port = server_control.host_request_port(Duration::from_secs(1), HostCalls::default());
    let runtime = HostRuntime {
        resolver: watch::channel(Arc::new(resolver)).1,
        admission,
        server_control,
        host_port,
        capacity: Arc::clone(&capacity),
        request_timeout: Duration::from_secs(1),
        frame_limit,
        background_failures,
        maintenance,
        request_ids: AtomicU64::new(0),
        trace_sample: TraceSample::default(),
        _init: Arc::new(()),
    };

    // No supervisor runs here, so an accepted request would wait forever.
    let dispatch = runtime.dispatch((), PayloadAdapter(vec![u8::MAX]));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), dispatch).await,
        Ok(Err(RuntimeError::RequestPayloadTooLarge { length, limit }))
            if length == frame_limit + 1 && limit == frame_limit
    ));
    assert!(matches!(
        admission_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(capacity.used.load(Ordering::SeqCst), 0);
    assert_status_unchanged(&status_tx.borrow(), &initial_status);

    let service = async {
        let command = admission_rx.recv().await.expect("admission command");
        command.admitted.send(Ok(12)).expect("admitted response");
        let Work {
            payload,
            frames,
            completion,
            ..
        } = command.work;
        assert!(payload.bytes().is_empty());
        drop(frames);
        completion.send(Ok(())).expect("completion response");
    };
    let (result, ()) = tokio::join!(runtime.dispatch((), PayloadAdapter(Vec::new())), service);

    result.expect("valid follow-up dispatch");
    assert_eq!(capacity.used.load(Ordering::SeqCst), 0);
    assert_status_unchanged(&status_tx.borrow(), &initial_status);
}
