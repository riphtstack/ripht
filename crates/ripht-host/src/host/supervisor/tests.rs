use std::collections::{BTreeMap, HashMap};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tracing_subscriber::prelude::*;

use super::{
    ControlCommand, FailureLedger, FailureSubject, OperationAllocator, OperationId,
    RETAINED_RETRY_DELAY, Rolls, ShutdownScope, SlotEventContext, SpawnIntent, StopIntent,
    StopRecord, SupervisorRuntime, finalize_shutdown_lifecycle, flush_pending_spawns,
    handle_slot_event, host_status, publish_status_if_changed, publish_terminal_shutdown,
    send_stop, test_snapshot_origin,
};
use crate::access::ObserverLease;
use crate::host::slot::{SlotCommand, SlotEvent};
use crate::host::{
    AdmissionCapacity, AdmissionCommand, BackgroundFailures, HostRequestPort, MaintenanceWake,
    ShutdownCompletion, ShutdownOutcome, Work,
};
use crate::host_call::HostCalls;
use crate::pool::{CompletionAction, ExitAction, Job, Lease, WorkerPool};
use crate::runtime::RuntimeError;
use crate::status::HostSnapshotPublication;
use crate::stream::StreamHub;
use crate::traced_slots::TracedSlots;
use crate::worker_memory::WorkerMemoryProbe;
use crate::{
    FactPublisher, HostSnapshot, HostSnapshotCursor, HostSnapshotUnavailable, PoolConfig,
    PoolConfigBuilder, ResolverConfig, RestartPolicy, RollError, RollOutcome, RollRequest,
    ServeMode, ServeResolver, ShutdownPhase, ShutdownRequest, WorkerCount, WorkerExit,
    WorkerMemoryPolicy, WorkerState, fact_channel,
};
use ripht_php_protocol::{HostDecision, HostRefusal, WorkerIdentity};
#[cfg(unix)]
use {
    super::{Supervisor, cleanup_bootstrap_children},
    crate::host::slot::{OwnedChild, StartLimits, run_slot},
    crate::host::{TraceConfiguration, TracePatterns},
    crate::runtime::{ChildWorker, WorkerCommand},
    tokio::sync::Mutex,
};

struct FakeMemoryProbe(Vec<super::WorkerMemoryObservation>);

fn test_fact_publisher() -> FactPublisher {
    fact_channel(NonZeroUsize::MIN)
        .expect("test fact channel")
        .0
}

fn test_background_failures() -> BackgroundFailures {
    let (maintenance, _receiver) = MaintenanceWake::channel();
    BackgroundFailures::new(maintenance)
}

fn test_resolver() -> watch::Sender<Arc<ServeResolver>> {
    let config = ResolverConfig {
        public_root: "src".into(),
        mode: ServeMode::DevelopmentServer,
        ..ResolverConfig::default()
    };
    let resolver =
        ServeResolver::new(Path::new(env!("CARGO_MANIFEST_DIR")), &config).expect("resolver");

    watch::channel(Arc::new(resolver)).0
}

fn test_streams() -> StreamHub {
    StreamHub::new(MaintenanceWake::channel().0)
}

#[cfg(all(test, unix))]
fn published_phase(status: &watch::Receiver<HostSnapshotPublication>) -> Option<ShutdownPhase> {
    match &*status.borrow() {
        HostSnapshotPublication::Snapshot(snapshot) => Some(snapshot.phase()),
        HostSnapshotPublication::Unavailable(_) => None,
    }
}

fn immediate_stop_deadline() -> watch::Receiver<tokio::time::Instant> {
    watch::channel(tokio::time::Instant::now()).1
}

fn exit_status(code: u8) -> ExitStatus {
    #[cfg(unix)]
    return std::os::unix::process::ExitStatusExt::from_raw(i32::from(code) << 8);
    #[cfg(windows)]
    return std::os::windows::process::ExitStatusExt::from_raw(u32::from(code));
}

fn stop_record(intent: StopIntent) -> StopRecord {
    let (deadline, _receiver) = watch::channel(tokio::time::Instant::now() + intent.grace);
    StopRecord { intent, deadline }
}

impl WorkerMemoryProbe for FakeMemoryProbe {
    fn observe(&mut self, _workers: &[WorkerIdentity]) -> Vec<super::WorkerMemoryObservation> {
        std::mem::take(&mut self.0)
    }
}

/// Samples worker memory once and applies `observation`.
async fn observe_one_sample(
    runtime: &mut SupervisorRuntime<(), ()>,
    observation: super::WorkerMemoryObservation,
) {
    let sampler = super::MemorySampler::spawn(Box::new(FakeMemoryProbe(vec![observation])));
    let sampled = sampler.wake();
    runtime.memory_sampler = Some(sampler);
    runtime.next_memory_sample = Some(tokio::time::Instant::now());

    runtime.observe_worker_memory().await;
    sampled.notified().await;
    runtime.observe_worker_memory().await;
}

#[test]
fn operation_allocator_never_reuses_terminal_identifier() {
    let mut operations = OperationAllocator {
        last: u64::MAX - 2,
        exhausted: false,
    };

    assert_eq!(operations.next(), Some(OperationId(u64::MAX - 1)));
    assert_eq!(operations.next(), None);
    assert_eq!(operations.next(), None);
    assert!(operations.is_exhausted());
}

fn test_config_builder() -> PoolConfigBuilder {
    PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
}

fn test_config() -> PoolConfig {
    test_config_builder().build().expect("pool config")
}

fn memory_policy() -> WorkerMemoryPolicy {
    WorkerMemoryPolicy::new(
        std::num::NonZeroU64::new(1024).expect("rss limit"),
        Duration::from_secs(1),
    )
    .expect("memory policy")
}

#[cfg(unix)]
fn trace_test_worker(slot_id: u32) -> ChildWorker {
    use std::process::Stdio;

    let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
        .expect("absolute command")
        .arg("30");
    let mut process = tokio::process::Command::new("/bin/sleep");
    process
        .arg("30")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    ChildWorker::from_test_child(
        process.spawn().expect("sleep process"),
        slot_id,
        NonZeroU64::MIN,
        &command,
    )
    .expect("trace test worker")
}

#[cfg(unix)]
#[tokio::test]
async fn trace_fanout_attempts_later_slots_and_retains_a_valid_desired_generation() {
    let count = NonZeroU32::new(3).expect("workers");
    let config = PoolConfig::builder(WorkerCount::Fixed(count))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let mut workers = (0..3).map(trace_test_worker).collect::<Vec<_>>();
    for worker in &workers {
        pool.mark_ready(worker.identity()).expect("ready worker");
    }
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    for worker in [&workers[0], &workers[2]] {
        runtime
            .trace_configurators
            .insert(worker.identity().into(), worker.trace_configurator());
    }

    let error = runtime
        .configure_trace(TracePatterns::from_lists(
            vec!["App\\*".to_string()],
            Vec::new(),
        ))
        .await
        .expect_err("middle slot is closed");
    assert!(matches!(
        error,
        RuntimeError::TraceDelivery {
            revision: 1,
            ref failed_slots,
        } if failed_slots == &[1]
    ));
    assert_eq!(
        workers[0].trace_configurator().pending_generation().await,
        Some(1)
    );
    assert_eq!(
        workers[2].trace_configurator().pending_generation().await,
        Some(1)
    );

    let desired = runtime
        .trace_configuration
        .as_ref()
        .expect("valid desired generation");
    assert_eq!(desired.revision, 1);
    assert!(
        desired
            .encoded_for(WorkerIdentity::new(
                1,
                NonZeroU64::new(2).expect("replacement generation"),
                NonZeroU32::new(20).expect("replacement pid"),
            ))
            .is_ok()
    );
    for worker in &mut workers {
        worker.stop(Duration::ZERO).await.expect("stop worker");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn failed_final_trace_sync_removes_a_starting_worker_from_service() {
    let config = test_config();
    let pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let mut worker = trace_test_worker(0);
    let identity = worker.identity();
    let trace_configurator = worker.trace_configurator();
    worker
        .stop(Duration::ZERO)
        .await
        .expect("close trace writer");
    let operation = OperationId(1);
    runtime.pending_spawns.insert(
        0,
        SpawnIntent {
            operation,
            slot_id: 0,
            generation: NonZeroU64::MIN,
            due: None,
            sent: Some(tokio::time::Instant::now()),
            epoch: 0,
        },
    );
    runtime.trace_configuration = Some(
        TraceConfiguration::new(
            2,
            TracePatterns::from_lists(vec!["App\\*".to_string()], Vec::new()),
        )
        .expect("trace configuration"),
    );
    let (slot, mut commands) = mpsc::channel(1);
    runtime.slots.insert(0, slot);

    runtime
        .handle_slot_event(SlotEvent::Spawned {
            operation,
            identity,
            template_epoch: None,
            trace_generation: Some(1),
            trace_configurator,
        })
        .await;

    let status = runtime.pool.status().next().expect("worker status");
    assert_eq!(status.state, WorkerState::Unavailable);
    assert_eq!(status.pid, Some(identity.pid().get()));
    assert!(!runtime.pending_spawns.contains_key(&0));
    assert!(matches!(
        commands.try_recv(),
        Ok(SlotCommand::Stop { expected, exit: WorkerExit::Crash, .. }) if expected == identity
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn draining_worker_receives_trace_selection_before_leasing_queued_work() {
    let config = test_config();
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let mut worker = trace_test_worker(0);
    let identity = worker.identity();
    pool.mark_ready(identity).expect("ready worker");
    pool.admit_reserved(Job {
        request_id: 7,
        payload: deadline_work(tokio::time::Instant::now() + Duration::from_secs(1)),
    })
    .expect("queued work");
    pool.request_shutdown_at(
        ShutdownRequest::graceful().build().expect("shutdown"),
        std::time::Instant::now(),
    )
    .expect("draining pool");
    assert_eq!(
        pool.status().next().expect("worker status").state,
        WorkerState::Draining
    );

    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let configurator = worker.trace_configurator();
    runtime
        .trace_configurators
        .insert(identity.into(), configurator.clone());

    assert_eq!(
        runtime
            .configure_trace(TracePatterns::from_lists(
                vec!["App\\*".to_string()],
                Vec::new()
            ))
            .await
            .expect("trace selection"),
        1
    );
    let lease = runtime
        .pool
        .lease_next(0)
        .expect("lease queued work")
        .expect("queued work");
    assert_eq!(lease.worker, identity);
    assert_eq!(lease.job.request_id, 7);
    assert_eq!(configurator.pending_generation().await, Some(1));
    worker.stop(Duration::ZERO).await.expect("stop worker");
}

fn deadline_runtime(
    config: PoolConfig,
    pool: WorkerPool<Work<()>>,
) -> (SupervisorRuntime<(), ()>, DeadlineSenders) {
    let (admission, admission_rx) = mpsc::unbounded_channel();
    let (maintenance, maintenance_rx) = MaintenanceWake::channel();
    let background_failures = BackgroundFailures::new(maintenance.clone());
    let (control, control_rx) = mpsc::channel(8);
    let (events, event_rx) = mpsc::channel(1);
    let (status_tx, _status) = watch::channel(host_status(&pool));
    let runtime = SupervisorRuntime {
        config,
        pool,
        init: Arc::new(()),
        rolls: Rolls::new(&BTreeMap::new(), test_resolver()),
        admission_rx,
        maintenance_rx,
        control_rx,
        event_rx,
        memory_sampler: None,
        memory_unavailable: BTreeMap::new(),
        next_memory_sample: None,
        status_tx,
        facts: test_fact_publisher(),
        background_failures,
        snapshot_origin: test_snapshot_origin(),
        streams: test_streams(),
        capacity: AdmissionCapacity::new(1),
        slots: BTreeMap::new(),
        trace_configurators: BTreeMap::new(),
        slot_tasks: JoinSet::new(),
        slot_owners: BTreeMap::new(),
        task_slots: HashMap::new(),
        operations: OperationAllocator::default(),
        active_cancellations: BTreeMap::new(),
        idle_since: BTreeMap::new(),
        stopping: BTreeMap::new(),
        pending_spawns: BTreeMap::new(),
        starts_canceled: watch::channel(false).0,
        stop_failures: FailureLedger::default(),
        retained_exits: BTreeMap::new(),
        retained_failure_ops: BTreeMap::new(),
        retained_retry_at: None,
        shutdown_started: None,
        shutdown_cleanup_deadline: None,
        shutdown_waiters: Vec::new(),
        completed_shutdown: None,
        abandoned_request_ids: Vec::new(),
        trace_configuration: None,
        traced_slots: TracedSlots::new(&BTreeMap::new()),
        admission_open: true,
        maintenance_open: true,
        control_open: true,
        event_open: true,
    };

    (
        runtime,
        DeadlineSenders {
            admission,
            maintenance,
            control,
            _events: events,
        },
    )
}

struct DeadlineSenders {
    admission: mpsc::UnboundedSender<AdmissionCommand<()>>,
    maintenance: MaintenanceWake,
    control: mpsc::Sender<ControlCommand>,
    _events: mpsc::Sender<SlotEvent<()>>,
}

fn deadline_work(deadline: tokio::time::Instant) -> Work<()> {
    let capacity = AdmissionCapacity::new(1);
    let (frames, _frame_rx) = mpsc::channel(1);
    let (cancel_tx, cancelled) = watch::channel(false);
    let (completion, _completed) = oneshot::channel();

    Work {
        payload: (),
        frames,
        cancel_tx,
        cancelled,
        completion,
        worker_control: None,
        host_port: None,
        observer: ObserverLease::new(None),
        _permit: capacity.try_acquire().expect("admission permit"),
        deadline,
        sampled: true,
        trace: true,
    }
}

#[test]
fn unchanged_status_is_not_published() {
    let pool = WorkerPool::<()>::from_fixed(
        PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .queue(NonZeroU32::MIN)
            .max_requests(NonZeroU32::MIN)
            .request_timeout(Duration::from_secs(1))
            .startup_timeout(Duration::from_secs(1))
            .shutdown_grace(Duration::from_secs(1))
            .restart(RestartPolicy::Never)
            .build()
            .expect("pool config"),
    )
    .expect("fixed pool");
    let (status_tx, status) = watch::channel(host_status(&pool));

    publish_status_if_changed(
        &status_tx,
        &test_fact_publisher(),
        &pool,
        &test_background_failures(),
        &test_snapshot_origin(),
        &test_streams(),
    );

    assert!(!status.has_changed().expect("status channel"));
}

#[test]
fn first_complete_status_uses_initial_revision() {
    let pool = WorkerPool::<()>::from_fixed(test_config()).expect("fixed pool");
    let (status_tx, status) = watch::channel(HostSnapshotPublication::Unavailable(
        HostSnapshotUnavailable::Incomplete,
    ));

    publish_status_if_changed(
        &status_tx,
        &test_fact_publisher(),
        &pool,
        &test_background_failures(),
        &test_snapshot_origin(),
        &test_streams(),
    );

    let HostSnapshotPublication::Snapshot(snapshot) = &*status.borrow() else {
        panic!("first complete snapshot was not published");
    };
    assert_eq!(snapshot.cursor().revision(), 1);
}

#[test]
fn background_failure_commits_in_the_next_snapshot_revision() {
    let pool = WorkerPool::<()>::from_fixed(test_config()).expect("fixed pool");
    let (maintenance, mut maintenance_rx) = MaintenanceWake::channel();
    let failures = BackgroundFailures::new(maintenance);
    let (status_tx, status) = watch::channel(host_status(&pool));

    assert!(failures.record());
    assert_eq!(maintenance_rx.try_recv(), Ok(()));
    publish_status_if_changed(
        &status_tx,
        &test_fact_publisher(),
        &pool,
        &failures,
        &test_snapshot_origin(),
        &test_streams(),
    );

    let HostSnapshotPublication::Snapshot(snapshot) = &*status.borrow() else {
        panic!("complete snapshot was not published");
    };
    assert_eq!(snapshot.cursor().revision(), 2);
    assert_eq!(snapshot.background_failures(), 1);
}

#[test]
fn maintenance_wakes_coalesce_while_failure_state_remains_durable() {
    let (maintenance, mut maintenance_rx) = MaintenanceWake::channel();
    let failures = BackgroundFailures::new(maintenance);

    for _ in 0..100_000 {
        assert!(failures.record());
    }

    assert_eq!(failures.count(), 100_000);
    assert_eq!(maintenance_rx.try_recv(), Ok(()));
    assert_eq!(
        maintenance_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );

    assert!(failures.record());
    assert_eq!(maintenance_rx.try_recv(), Ok(()));
    assert_eq!(failures.count(), 100_001);
}

#[test]
fn revision_exhaustion_replaces_the_cached_snapshot_with_a_typed_failure() {
    let mut pool = WorkerPool::<()>::from_fixed(test_config()).expect("fixed pool");
    let exhausted_cursor = HostSnapshotCursor::maximum(test_snapshot_origin());
    let exhausted = HostSnapshot::new(
        exhausted_cursor.clone(),
        ShutdownPhase::Running,
        pool.status().cloned().collect(),
        pool.queued(),
        0,
    );
    let (status_tx, status) =
        watch::channel(HostSnapshotPublication::Snapshot(Arc::new(exhausted)));
    pool.request_shutdown_at(
        ShutdownRequest::graceful().build().expect("shutdown"),
        std::time::Instant::now(),
    )
    .expect("shutdown transition");

    publish_status_if_changed(
        &status_tx,
        &test_fact_publisher(),
        &pool,
        &test_background_failures(),
        &test_snapshot_origin(),
        &test_streams(),
    );

    assert_eq!(
        *status.borrow(),
        HostSnapshotPublication::Unavailable(HostSnapshotUnavailable::RevisionExhausted {
            last_complete: exhausted_cursor,
        })
    );
}

#[test]
fn changed_worker_and_shutdown_facts_follow_supervisor_order() {
    let mut pool = WorkerPool::<()>::from_fixed(test_config()).expect("fixed pool");
    let (status_tx, _status) = watch::channel(host_status(&pool));
    let (facts, mut subscriber) =
        fact_channel(NonZeroUsize::new(8).expect("fact capacity")).expect("test fact channel");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(42).expect("pid"));

    pool.mark_ready(identity).expect("ready worker");
    publish_status_if_changed(
        &status_tx,
        &facts,
        &pool,
        &test_background_failures(),
        &test_snapshot_origin(),
        &test_streams(),
    );
    let worker = match subscriber.try_receive().expect("worker fact") {
        crate::HostFact::WorkerChanged(worker) => worker,
        fact => panic!("unexpected fact: {fact:?}"),
    };
    assert_eq!(worker.state, WorkerState::Idle);

    pool.request_shutdown_at(
        ShutdownRequest::graceful()
            .build()
            .expect("graceful shutdown"),
        std::time::Instant::now(),
    )
    .expect("shutdown");
    publish_status_if_changed(
        &status_tx,
        &facts,
        &pool,
        &test_background_failures(),
        &test_snapshot_origin(),
        &test_streams(),
    );

    assert!(matches!(
        subscriber.try_receive(),
        Ok(crate::HostFact::WorkerChanged(worker)) if worker.state == WorkerState::Draining
    ));
    assert_eq!(
        subscriber.try_receive(),
        Ok(crate::HostFact::ShutdownChanged(ShutdownPhase::Draining))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn startup_error_is_prompt_while_supervisor_retains_cleanup_ownership() {
    use crate::runtime::ProcessFaultControl;

    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_millis(20))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config");
    let faults = ProcessFaultControl::default();
    let kill_gate = faults.block_next_kill();
    let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
        .expect("absolute command")
        .arg("30")
        .with_process_fault_control(&faults);
    let pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let (admission_tx, admission_rx) = mpsc::unbounded_channel();
    let (_maintenance_tx, maintenance_rx) = MaintenanceWake::channel();
    let (control_tx, control_rx) = mpsc::channel(1);
    let (status_tx, _status_rx) = watch::channel(host_status(&pool));
    let (ready_tx, ready_rx) = oneshot::channel();
    let supervisor = Supervisor {
        config,
        pool,
        resolver_tx: test_resolver(),
        commands: BTreeMap::from([(0, command)]),
        init: Arc::new(()),
        admission_rx,
        maintenance_rx,
        control_rx,
        status_tx,
        ready_tx,
        capacity: AdmissionCapacity::new(2),
        facts: test_fact_publisher(),
        background_failures: test_background_failures(),
        snapshot_origin: test_snapshot_origin(),
        streams: test_streams(),
    };
    let task = tokio::spawn(supervisor.launch(None));

    let startup = tokio::time::timeout(Duration::from_millis(250), ready_rx)
        .await
        .expect("startup result was prompt")
        .expect("startup channel remained owned");
    assert!(matches!(startup, Err(RuntimeError::StartupTimeout)));
    tokio::time::timeout(Duration::from_millis(250), kill_gate.wait_until_blocked())
        .await
        .expect("supervisor entered retained-child cleanup");
    assert!(!task.is_finished());

    kill_gate.release();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("cleanup completed after release")
        .expect("supervisor task joined");
    drop((admission_tx, control_tx));
}

#[cfg(unix)]
#[tokio::test]
async fn dropped_ready_receiver_uses_runtime_transition_and_reaps_with_channels_open() {
    use std::process::Stdio;

    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config");
    let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
        .expect("absolute command")
        .arg("30");
    let mut process = tokio::process::Command::new("/bin/sleep");
    process
        .arg("30")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = ChildWorker::from_test_child(
        process.spawn().expect("sleep process"),
        0,
        NonZeroU64::MIN,
        &command,
    )
    .expect("owned child");
    let identity = child.identity();
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    pool.mark_ready(identity).expect("ready worker");
    let (admission, admission_rx) = mpsc::unbounded_channel();
    let (_maintenance, maintenance_rx) = MaintenanceWake::channel();
    let (control, control_rx) = mpsc::channel(2);
    let (status_tx, mut status) = watch::channel(host_status(&pool));
    let (ready_tx, ready_rx) = oneshot::channel();
    drop(ready_rx);
    let supervisor = Supervisor {
        config,
        pool,
        resolver_tx: test_resolver(),
        commands: BTreeMap::from([(0, command)]),
        init: Arc::new(()),
        admission_rx,
        maintenance_rx,
        control_rx,
        status_tx,
        ready_tx,
        capacity: AdmissionCapacity::new(2),
        facts: test_fact_publisher(),
        background_failures: test_background_failures(),
        snapshot_origin: test_snapshot_origin(),
        streams: test_streams(),
    };
    let task = tokio::spawn(supervisor.launch_slot_runtime(BTreeMap::from([(0, child)])));

    tokio::time::timeout(Duration::from_secs(1), async {
        while published_phase(&status) != Some(ShutdownPhase::Stopped) {
            status.changed().await.expect("supervisor status sender");
        }
    })
    .await
    .expect("dropped startup receiver converged");
    assert!(control.try_reserve().is_ok());
    assert!(!process_exists(identity.pid().get()));
    let (waiter, completion) = oneshot::channel();
    control
        .send(ControlCommand::WaitStopped(waiter))
        .await
        .expect("wait command");
    let outcome = completion
        .await
        .expect("wait response")
        .expect("confirmed shutdown");
    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);

    drop((control, admission));
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("supervisor exit")
        .expect("supervisor task");
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(unix)]
struct TestRuntimeFixture {
    runtime: SupervisorRuntime<(), ()>,
    control: mpsc::Sender<ControlCommand>,
    admission: mpsc::UnboundedSender<AdmissionCommand<()>>,
    _maintenance: MaintenanceWake,
    status: watch::Receiver<HostSnapshotPublication>,
    aborts: Vec<tokio::task::AbortHandle>,
}

#[cfg(unix)]
fn runtime_with_real_children(
    count: u32,
    faults: &crate::runtime::ProcessFaultControl,
) -> TestRuntimeFixture {
    use std::process::Stdio;

    let count = NonZeroU32::new(count).expect("nonzero test worker count");
    let config = PoolConfig::builder(WorkerCount::Fixed(count))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config");
    let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
        .expect("absolute command")
        .arg("30")
        .with_process_fault_control(faults);
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let (event_tx, event_rx) = mpsc::channel(count.get() as usize * 4);
    let mut slots = BTreeMap::new();
    let mut slot_tasks = JoinSet::new();
    let mut slot_owners = BTreeMap::new();
    let mut task_slots = HashMap::new();
    let mut aborts = Vec::new();
    for slot_id in 0..count.get() {
        let mut process = tokio::process::Command::new("/bin/sleep");
        process
            .arg("30")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let child = ChildWorker::from_test_child(
            process.spawn().expect("sleep process"),
            slot_id,
            NonZeroU64::MIN,
            &command,
        )
        .expect("owned child");
        pool.mark_ready(child.identity()).expect("ready worker");
        let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
        let (slot_tx, slot_rx) = mpsc::channel(1);
        let task = slot_tasks.spawn(run_slot(
            slot_id,
            Arc::clone(&owner),
            command.clone(),
            Arc::new(()),
            StartLimits {
                timeout: Duration::from_secs(1),
                canceled: watch::channel(false).1,
            },
            slot_rx,
            event_tx.clone(),
        ));
        task_slots.insert(task.id(), slot_id);
        aborts.push(task);
        slots.insert(slot_id, slot_tx);
        slot_owners.insert(slot_id, owner);
    }
    drop(event_tx);
    let (runtime, senders) = deadline_runtime(config, pool);
    let runtime = SupervisorRuntime {
        event_rx,
        capacity: AdmissionCapacity::new(count.get() as usize + 1),
        slots,
        slot_tasks,
        slot_owners,
        task_slots,
        idle_since: (0..count.get())
            .map(|slot_id| (slot_id, tokio::time::Instant::now()))
            .collect(),
        ..runtime
    };
    let status = runtime.status_tx.subscribe();
    TestRuntimeFixture {
        runtime,
        control: senders.control,
        admission: senders.admission,
        _maintenance: senders.maintenance,
        status,
        aborts,
    }
}

#[tokio::test(start_paused = true)]
async fn runtime_without_deadlines_stays_quiescent_until_explicit_wake() {
    let config = test_config();
    let pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let (mut runtime, senders) = deadline_runtime(config, pool);
    let started = tokio::time::Instant::now();
    let receive = runtime.receive_once();
    tokio::pin!(receive);

    assert!(
        tokio::time::timeout(Duration::from_secs(10), &mut receive)
            .await
            .is_err()
    );
    assert_eq!(
        tokio::time::Instant::now(),
        started + Duration::from_secs(10)
    );

    senders.maintenance.notify();
    receive.await;
}

#[tokio::test(start_paused = true)]
async fn expired_idle_deadline_becomes_inert_during_shutdown() {
    let idle_timeout = Duration::from_secs(5);
    let config = test_config_builder()
        .idle_timeout(idle_timeout)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    pool.mark_ready(WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN))
        .expect("ready worker");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let started = tokio::time::Instant::now();
    runtime.idle_since.insert(
        0,
        started.checked_sub(idle_timeout).expect("idle timestamp"),
    );
    runtime
        .transition_shutdown(
            ShutdownRequest::graceful()
                .drain(Duration::from_secs(10))
                .deadline(Duration::from_secs(20))
                .build()
                .expect("shutdown request"),
        )
        .expect("shutdown transition");

    assert!(runtime.idle_since.is_empty());
    runtime.idle_since.insert(
        0,
        started.checked_sub(idle_timeout).expect("idle timestamp"),
    );
    assert_eq!(
        runtime.next_deadline(),
        Some(started + Duration::from_secs(10))
    );

    let receive = runtime.receive_once();
    tokio::pin!(receive);
    assert!(
        tokio::time::timeout(Duration::from_secs(9), &mut receive)
            .await
            .is_err()
    );

    receive.await;

    assert_eq!(
        tokio::time::Instant::now(),
        started + Duration::from_secs(10)
    );
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn bootstrap_cleanup_retries_exact_children_with_capped_progress_backoff() {
    use std::process::Stdio;

    use crate::runtime::ProcessFaultControl;

    let persistent = ProcessFaultControl::default();
    persistent.fail_persistently(false, false, true);
    let progressing = ProcessFaultControl::default();
    progressing.fail_persistently(false, false, true);

    let mut children = BTreeMap::new();
    let mut pids = Vec::new();
    for (slot_id, faults) in [(0, &persistent), (1, &progressing)] {
        let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
            .expect("absolute command")
            .arg("30")
            .with_process_fault_control(faults);
        let mut process = tokio::process::Command::new("/bin/sleep");
        process
            .arg("30")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let child = ChildWorker::from_test_child(
            process.spawn().expect("sleep process"),
            slot_id,
            NonZeroU64::MIN,
            &command,
        )
        .expect("owned child");
        pids.push(child.identity().pid().get());
        children.insert(slot_id, OwnedChild::Ready(child));
    }

    // Bootstrap cleanup stops with a zero grace, so the first pass signals both
    // children before it waits on either. What the retry loop still owes after
    // that is an exact reap, and the wait cadence below is what measures it —
    // liveness is not the retry's subject.
    let task = tokio::spawn(cleanup_bootstrap_children(children));
    wait_for_process_attempts(&persistent, 1).await;
    wait_for_process_exit(pids[0]).await;
    wait_for_process_exit(pids[1]).await;

    for delay in [100, 200, 400, 800, 1_000, 1_000].map(Duration::from_millis) {
        let attempts = persistent.wait_attempts();
        tokio::time::advance(delay - Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(persistent.wait_attempts(), attempts);

        tokio::time::advance(Duration::from_millis(1)).await;
        wait_for_process_attempts(&persistent, attempts + 1).await;
    }

    progressing.release();
    let attempts = persistent.wait_attempts();
    tokio::time::advance(Duration::from_millis(999)).await;
    tokio::task::yield_now().await;
    assert_eq!(persistent.wait_attempts(), attempts);

    tokio::time::advance(Duration::from_millis(1)).await;
    wait_for_process_attempts(&persistent, attempts + 1).await;

    // The reaped child leaves the set, so the backoff resets to its initial
    // delay rather than continuing at the cap.
    let attempts = persistent.wait_attempts();
    tokio::time::advance(Duration::from_millis(99)).await;
    tokio::task::yield_now().await;
    assert_eq!(persistent.wait_attempts(), attempts);

    tokio::time::advance(Duration::from_millis(1)).await;
    wait_for_process_attempts(&persistent, attempts + 1).await;

    persistent.release();
    tokio::time::advance(Duration::from_millis(200)).await;
    task.await.expect("bootstrap cleanup task");
    assert!(pids.iter().all(|pid| !process_exists(*pid)));
}

#[cfg(unix)]
async fn wait_for_process_attempts(faults: &crate::runtime::ProcessFaultControl, expected: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);

    loop {
        if faults.wait_attempts() >= expected {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "cleanup attempt {expected} was not observed"
        );
        tokio::task::yield_now().await;
    }
}

#[cfg(unix)]
async fn wait_for_process_exit(pid: u32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);

    loop {
        if !process_exists(pid) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "process {pid} remained live after cleanup progress"
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn next_deadline_selects_every_source_and_the_earliest_candidate() {
    let started = tokio::time::Instant::now();

    let config = test_config();
    let mut pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let queued = started + Duration::from_secs(7);
    pool.admit_reserved(Job {
        request_id: 1,
        payload: deadline_work(queued),
    })
    .expect("queued work");
    let (runtime, _maintenance) = deadline_runtime(config, pool);
    assert_eq!(runtime.next_deadline(), Some(queued));

    let idle_timeout = Duration::from_secs(9);
    let config = test_config_builder()
        .idle_timeout(idle_timeout)
        .build()
        .expect("pool config");
    let pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let (mut runtime, _maintenance) = deadline_runtime(config, pool);
    runtime.idle_since.insert(0, started);
    assert_eq!(runtime.next_deadline(), Some(started + idle_timeout));

    let config = test_config();
    let mut pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    pool.mark_ready(WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN))
        .expect("ready worker");
    let (mut runtime, _maintenance) = deadline_runtime(config, pool);
    runtime
        .transition_shutdown(
            ShutdownRequest::graceful()
                .drain(Duration::from_secs(10))
                .deadline(Duration::from_secs(20))
                .build()
                .expect("shutdown request"),
        )
        .expect("shutdown transition");
    assert_eq!(
        runtime.next_deadline(),
        Some(started + Duration::from_secs(10))
    );

    tokio::time::advance(Duration::from_secs(3)).await;
    runtime
        .transition_shutdown(
            ShutdownRequest::graceful()
                .drain(Duration::from_secs(8))
                .deadline(Duration::from_secs(15))
                .build()
                .expect("tighter shutdown request"),
        )
        .expect("tighter shutdown transition");
    assert_eq!(
        runtime.next_deadline(),
        Some(started + Duration::from_secs(8))
    );

    tokio::time::advance(Duration::from_secs(5)).await;
    runtime.advance_shutdown();
    assert_eq!(
        runtime.pool.shutdown_snapshot().phase,
        ShutdownPhase::Canceling
    );
    assert_eq!(
        runtime.next_deadline(),
        Some(started + Duration::from_secs(15))
    );

    let retained = started + Duration::from_secs(5);
    runtime.retained_retry_at = Some(retained);
    assert_eq!(runtime.next_deadline(), Some(retained));

    runtime.idle_since.insert(0, started);
    runtime
        .pool
        .admit_reserved(Job {
            request_id: 2,
            payload: deadline_work(started + Duration::from_secs(6)),
        })
        .expect_err("shutdown refuses new queued work");
    assert_eq!(runtime.next_deadline(), Some(retained));

    let mixed_started = tokio::time::Instant::now();
    let config = test_config_builder()
        .idle_timeout(Duration::from_secs(11))
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    pool.mark_ready(WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN))
        .expect("ready worker");
    pool.admit_reserved(Job {
        request_id: 3,
        payload: deadline_work(mixed_started + Duration::from_secs(12)),
    })
    .expect("queued work before shutdown");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    runtime.idle_since.insert(0, mixed_started);
    runtime
        .transition_shutdown(
            ShutdownRequest::graceful()
                .drain(Duration::from_secs(10))
                .deadline(Duration::from_secs(20))
                .build()
                .expect("shutdown request"),
        )
        .expect("shutdown transition");
    runtime.retained_retry_at = Some(mixed_started + Duration::from_secs(5));

    assert_eq!(
        runtime.next_deadline(),
        Some(mixed_started + Duration::from_secs(5))
    );

    runtime.retained_retry_at = None;
    assert_eq!(
        runtime.next_deadline(),
        Some(mixed_started + Duration::from_secs(10))
    );
}

#[tokio::test(start_paused = true)]
async fn enabled_memory_sampling_adds_a_running_deadline() {
    let started = tokio::time::Instant::now();
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .worker_memory(memory_policy())
        .build()
        .expect("pool config");
    let pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let sample = started + Duration::from_secs(4);
    runtime.next_memory_sample = Some(sample);

    assert_eq!(runtime.next_deadline(), Some(sample));

    runtime
        .transition_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .expect("shutdown transition");
    assert_eq!(runtime.next_deadline(), None);
}

#[tokio::test(start_paused = true)]
async fn memory_sample_recycles_exact_idle_worker() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .worker_memory(memory_policy())
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::OnCrash)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(identity).expect("ready");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let (slot_tx, mut slot_rx) = mpsc::channel(1);
    runtime.slots.insert(0, slot_tx);
    observe_one_sample(
        &mut runtime,
        super::WorkerMemoryObservation::Measured {
            identity,
            rss_bytes: 2048,
        },
    )
    .await;

    assert_eq!(
        runtime.pool.status().next().expect("status").state,
        WorkerState::Stopping
    );
    match slot_rx.recv().await.expect("stop command") {
        SlotCommand::Stop { expected, exit, .. } => {
            assert_eq!(expected, identity);
            assert_eq!(exit, WorkerExit::Recycled);
        }
        _ => panic!("unexpected command"),
    }
}

#[tokio::test(start_paused = true)]
async fn unavailable_memory_sample_is_fail_open() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .worker_memory(memory_policy())
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::OnCrash)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(identity).expect("ready");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    observe_one_sample(
        &mut runtime,
        super::WorkerMemoryObservation::Unavailable {
            identity,
            reason: super::WorkerMemoryUnavailableReason::MemoryReadFailed(
                "test observation failure".to_string(),
            ),
        },
    )
    .await;

    assert_eq!(
        runtime.pool.status().next().expect("status").state,
        WorkerState::Idle
    );
}

#[tokio::test(start_paused = true)]
async fn retained_retry_deadline_does_not_wake_early() {
    let config = test_config();
    let pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let (mut runtime, _maintenance) = deadline_runtime(config, pool);
    let started = tokio::time::Instant::now();
    runtime.retained_retry_at = Some(started + RETAINED_RETRY_DELAY);
    let receive = runtime.receive_once();
    tokio::pin!(receive);

    assert!(
        tokio::time::timeout(
            RETAINED_RETRY_DELAY - Duration::from_millis(1),
            &mut receive
        )
        .await
        .is_err()
    );
    assert_eq!(
        tokio::time::Instant::now(),
        started + RETAINED_RETRY_DELAY - Duration::from_millis(1)
    );

    receive.await;

    assert_eq!(tokio::time::Instant::now(), started + RETAINED_RETRY_DELAY);
}

#[cfg(unix)]
#[tokio::test]
async fn join_error_recovers_exact_owner_before_terminal_completion() {
    let faults = crate::runtime::ProcessFaultControl::default();
    faults.fail_persistently(false, true, true);
    let fixture = runtime_with_real_children(1, &faults);
    let mut runtime = fixture.runtime;
    let expected = runtime
        .slot_owners
        .get(&0)
        .expect("slot owner")
        .lock()
        .await
        .as_ref()
        .and_then(OwnedChild::identity)
        .expect("exact child identity");
    fixture.aborts[0].abort();
    let joined = runtime.slot_tasks.join_next_with_id().await;
    assert!(matches!(joined, Some(Err(ref error)) if error.is_cancelled()));
    runtime.handle_joined_slot(joined).await;

    assert!(runtime.task_slots.is_empty());
    assert!(runtime.slot_owners.is_empty());
    assert!(runtime.slot_tasks.is_empty());
    let retained = runtime.retained_exits.get(&0).expect("retained child");
    assert_eq!(retained.identity(), Some(expected));
    assert!(retained.is_live());
    assert!(runtime.pool.has_owned_workers());
    assert!(runtime.completed_shutdown.is_none());
    assert_eq!(
        runtime.pool.shutdown_snapshot().phase,
        ShutdownPhase::Forced
    );
    assert_eq!(runtime.stop_failures.0.len(), 2);

    faults.release();
    runtime.maintain_runtime().await;

    assert!(!runtime.pool.has_owned_workers());
    assert!(runtime.retained_exits.is_empty());
    assert!(runtime.retained_failure_ops.is_empty());
    assert_eq!(
        runtime.pool.shutdown_snapshot().phase,
        ShutdownPhase::Stopped
    );
    assert!(matches!(
        runtime.completed_shutdown,
        Some(ShutdownCompletion::Failure(_))
    ));
    let failures = runtime.stop_failures.public_failures();
    assert_eq!(failures.len(), 1);
    assert!(failures[0].1.contains("task"));
    drop((fixture.control, fixture.admission));
}

#[cfg(unix)]
#[tokio::test]
async fn wait_stopped_remains_pending_until_failed_reap_is_retried() {
    let faults = crate::runtime::ProcessFaultControl::default();
    faults.fail_persistently(false, true, true);
    let fixture = runtime_with_real_children(1, &faults);
    let task = tokio::spawn(fixture.runtime.run());
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    fixture
        .control
        .send(ControlCommand::RequestShutdown {
            request: ShutdownRequest::forced(None),
            scope: ShutdownScope::Any,
            result: shutdown_tx,
        })
        .await
        .expect("shutdown command");
    shutdown_rx
        .await
        .expect("shutdown response")
        .expect("shutdown");
    let (waiter, mut completion) = oneshot::channel();
    fixture
        .control
        .send(ControlCommand::WaitStopped(waiter))
        .await
        .expect("wait command");
    assert!(
        tokio::time::timeout(Duration::from_millis(75), &mut completion)
            .await
            .is_err()
    );

    faults.release();
    let outcome = tokio::time::timeout(Duration::from_secs(1), completion)
        .await
        .expect("completion after reap")
        .expect("wait channel")
        .expect("transient cleanup failure resolved");
    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_eq!(
        published_phase(&fixture.status).expect("complete snapshot"),
        ShutdownPhase::Stopped
    );
    drop((fixture.control, fixture.admission));
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("runtime exit")
        .expect("runtime task");
}

#[cfg(unix)]
#[tokio::test]
async fn allocator_exhaustion_reaps_all_owned_slots_before_failure_completion() {
    let faults = crate::runtime::ProcessFaultControl::default();
    let fixture = runtime_with_real_children(2, &faults);
    let mut runtime = fixture.runtime;
    runtime.operations = OperationAllocator {
        last: u64::MAX - 2,
        exhausted: false,
    };
    let task = tokio::spawn(runtime.run());
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    fixture
        .control
        .send(ControlCommand::RequestShutdown {
            request: ShutdownRequest::forced(None),
            scope: ShutdownScope::Any,
            result: shutdown_tx,
        })
        .await
        .expect("shutdown command");
    shutdown_rx
        .await
        .expect("shutdown response")
        .expect("shutdown");
    let (waiter, completion) = oneshot::channel();
    fixture
        .control
        .send(ControlCommand::WaitStopped(waiter))
        .await
        .expect("wait command");
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), completion)
            .await
            .expect("terminal completion")
            .expect("wait channel"),
        Err(RuntimeError::StopFailures(failures))
            if failures.iter().any(|(_, message)| message.contains("identifier space exhausted"))
    ));
    assert_eq!(
        published_phase(&fixture.status).expect("complete snapshot"),
        ShutdownPhase::Stopped
    );
    drop((fixture.control, fixture.admission));
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("runtime exit")
        .expect("runtime task");
}

#[tokio::test]
async fn stale_stop_rejection_never_mutates_or_commands_replacement() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::OnCrash)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
    let stale = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(stale).expect("initial ready");
    let ExitAction::Restart { generation } = pool
        .worker_exited(stale, WorkerExit::Crash)
        .expect("initial exit")
    else {
        panic!("crashed worker did not restart");
    };
    let replacement =
        WorkerIdentity::new(0, generation, NonZeroU32::new(2).expect("replacement pid"));
    pool.mark_ready(replacement).expect("replacement ready");
    let (slot, mut commands) = mpsc::channel(1);
    let slots = BTreeMap::from([(0, slot)]);
    let intent = StopIntent {
        operation: OperationId(1),
        expected: stale,
        grace: Duration::ZERO,
        exit: WorkerExit::Crash,
    };
    let mut stopping = BTreeMap::from([(stale.into(), stop_record(intent))]);
    let mut cancellations = BTreeMap::new();
    let mut idle_since = BTreeMap::new();
    let mut pending_spawns = BTreeMap::new();
    let mut failures = FailureLedger::default();
    let mut operations = OperationAllocator::default();

    handle_slot_event::<()>(
        SlotEvent::StopRejected {
            operation: intent.operation,
            expected: stale,
        },
        SlotEventContext {
            pool: &mut pool,
            slots: &slots,
            active_cancellations: &mut cancellations,
            idle_since: &mut idle_since,
            stopping: &mut stopping,
            pending_spawns: &mut pending_spawns,
            stop_failures: &mut failures,
            operations: &mut operations,
            accepted_spawn: None,
        },
    )
    .await;

    let status = pool.status().next().expect("replacement status");
    assert_eq!(status.generation, replacement.generation());
    assert_eq!(status.pid, Some(replacement.pid().get()));
    assert_eq!(status.state, WorkerState::Idle);
    assert!(commands.try_recv().is_err());
}

#[tokio::test]
async fn stale_run_rejection_never_mutates_replacement() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::OnCrash)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
    let stale = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(stale).expect("initial ready");
    let ExitAction::Restart { generation } = pool
        .worker_exited(stale, WorkerExit::Crash)
        .expect("initial exit")
    else {
        panic!("crashed worker did not restart");
    };
    let replacement =
        WorkerIdentity::new(0, generation, NonZeroU32::new(2).expect("replacement pid"));
    pool.mark_ready(replacement).expect("replacement ready");
    let capacity = AdmissionCapacity::new(1);
    let permit = capacity.try_acquire().expect("admission permit");
    let (frames, _frame_rx) = mpsc::channel(1);
    let (cancel_tx, cancelled) = watch::channel(false);
    let (completion, completed) = oneshot::channel();
    let lease = Lease {
        worker: stale,
        job: Job {
            request_id: 7,
            payload: Work {
                payload: (),
                frames,
                cancel_tx,
                cancelled,
                completion,
                worker_control: None,
                host_port: None,
                observer: ObserverLease::new(None),
                _permit: permit,
                deadline: tokio::time::Instant::now() + Duration::from_secs(1),
                sampled: true,
                trace: true,
            },
        },
    };
    let slots = BTreeMap::new();
    let mut stopping = BTreeMap::new();
    let mut cancellations = BTreeMap::new();
    let mut idle_since = BTreeMap::new();
    let mut pending_spawns = BTreeMap::new();
    let mut failures = FailureLedger::default();
    let mut operations = OperationAllocator::default();

    handle_slot_event(
        SlotEvent::RunRejected {
            expected: stale,
            lease,
        },
        SlotEventContext {
            pool: &mut pool,
            slots: &slots,
            active_cancellations: &mut cancellations,
            idle_since: &mut idle_since,
            stopping: &mut stopping,
            pending_spawns: &mut pending_spawns,
            stop_failures: &mut failures,
            operations: &mut operations,
            accepted_spawn: None,
        },
    )
    .await;

    assert!(matches!(
        completed.await,
        Ok(Err(RuntimeError::WorkerUnavailable))
    ));
    let status = pool.status().next().expect("replacement status");
    assert_eq!(status.generation, replacement.generation());
    assert_eq!(status.pid, Some(replacement.pid().get()));
    assert_eq!(status.state, WorkerState::Idle);
}

#[tokio::test]
async fn stale_spawn_rejection_never_mutates_replacement() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::OnCrash)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
    let initial = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(initial).expect("initial ready");
    let ExitAction::Restart { generation } = pool
        .worker_exited(initial, WorkerExit::Crash)
        .expect("initial exit")
    else {
        panic!("crashed worker did not restart");
    };
    let replacement =
        WorkerIdentity::new(0, generation, NonZeroU32::new(2).expect("replacement pid"));
    pool.mark_ready(replacement).expect("replacement ready");
    let slots = BTreeMap::new();
    let pending = SpawnIntent {
        operation: OperationId(2),
        slot_id: 0,
        generation,
        due: None,
        sent: Some(tokio::time::Instant::now()),
        epoch: 0,
    };
    let mut pending_spawns = BTreeMap::from([(0, pending)]);
    let mut stopping = BTreeMap::new();
    let mut cancellations = BTreeMap::new();
    let mut idle_since = BTreeMap::new();
    let mut failures = FailureLedger::default();
    let mut operations = OperationAllocator::default();

    handle_slot_event::<()>(
        SlotEvent::SpawnRejected {
            operation: OperationId(1),
            slot_id: 0,
            generation,
            actual: Some(replacement),
        },
        SlotEventContext {
            pool: &mut pool,
            slots: &slots,
            active_cancellations: &mut cancellations,
            idle_since: &mut idle_since,
            stopping: &mut stopping,
            pending_spawns: &mut pending_spawns,
            stop_failures: &mut failures,
            operations: &mut operations,
            accepted_spawn: None,
        },
    )
    .await;

    let status = pool.status().next().expect("replacement status");
    assert_eq!(status.generation, replacement.generation());
    assert_eq!(status.pid, Some(replacement.pid().get()));
    assert_eq!(status.state, WorkerState::Idle);
    assert_eq!(
        pending_spawns.get(&0).map(|intent| intent.operation),
        Some(OperationId(2))
    );
}

#[tokio::test]
async fn matching_spawn_rejection_preserves_and_reconciles_actual_child() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::OnCrash)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
    let initial = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(initial).expect("initial ready");
    let ExitAction::Restart { generation } = pool
        .worker_exited(initial, WorkerExit::Crash)
        .expect("initial exit")
    else {
        panic!("crashed worker did not restart");
    };
    let actual = WorkerIdentity::new(0, generation, NonZeroU32::new(2).expect("actual pid"));
    let intent = SpawnIntent {
        operation: OperationId(1),
        slot_id: 0,
        generation,
        due: None,
        sent: Some(tokio::time::Instant::now()),
        epoch: 0,
    };
    let mut pending_spawns = BTreeMap::from([(0, intent)]);
    let (slot, mut commands) = mpsc::channel(1);
    let slots = BTreeMap::from([(0, slot)]);
    let mut stopping = BTreeMap::new();
    let mut cancellations = BTreeMap::new();
    let mut idle_since = BTreeMap::new();
    let mut failures = FailureLedger::default();
    let mut operations = OperationAllocator::default();

    handle_slot_event::<()>(
        SlotEvent::SpawnRejected {
            operation: intent.operation,
            slot_id: 0,
            generation,
            actual: Some(actual),
        },
        SlotEventContext {
            pool: &mut pool,
            slots: &slots,
            active_cancellations: &mut cancellations,
            idle_since: &mut idle_since,
            stopping: &mut stopping,
            pending_spawns: &mut pending_spawns,
            stop_failures: &mut failures,
            operations: &mut operations,
            accepted_spawn: None,
        },
    )
    .await;

    let status = pool.status().next().expect("retained status");
    assert_eq!(status.generation, generation);
    assert_eq!(status.pid, Some(actual.pid().get()));
    assert_eq!(status.state, WorkerState::Unavailable);
    assert!(pending_spawns.is_empty());
    assert!(matches!(
        commands.recv().await,
        Some(SlotCommand::Stop { expected, .. }) if expected == actual
    ));
}

#[tokio::test]
async fn matching_spawn_rejection_reconciles_different_live_generation() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::OnCrash)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let initial = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(initial).expect("initial ready");
    let ExitAction::Restart { generation } = pool
        .worker_exited(initial, WorkerExit::Crash)
        .expect("initial exit")
    else {
        panic!("crashed worker did not restart");
    };
    let actual = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(2).expect("actual pid"));
    let intent = SpawnIntent {
        operation: OperationId(1),
        slot_id: 0,
        generation,
        due: None,
        sent: Some(tokio::time::Instant::now()),
        epoch: 0,
    };
    let pending_spawns = BTreeMap::from([(0, intent)]);
    let (slot, mut commands) = mpsc::channel(1);
    let slots = BTreeMap::from([(0, slot)]);
    let (runtime, _senders) = deadline_runtime(config, pool);
    let mut runtime = SupervisorRuntime {
        slots,
        operations: OperationAllocator {
            last: intent.operation.0,
            exhausted: false,
        },
        pending_spawns,
        ..runtime
    };

    runtime
        .handle_slot_event(SlotEvent::SpawnRejected {
            operation: intent.operation,
            slot_id: 0,
            generation,
            actual: Some(actual),
        })
        .await;

    let status = runtime.pool.status().next().expect("retained status");
    assert_eq!(status.generation, actual.generation());
    assert_eq!(status.pid, Some(actual.pid().get()));
    assert_eq!(status.state, WorkerState::Unavailable);
    assert!(runtime.shutdown_started.is_some());
    assert_eq!(
        runtime.pool.shutdown_snapshot().phase,
        ShutdownPhase::Forced
    );
    assert_eq!(runtime.pool.queued(), 0);
    assert!(runtime.pending_spawns.is_empty());
    assert!(matches!(
        commands.recv().await,
        Some(SlotCommand::Stop { expected, .. }) if expected == actual
    ));

    runtime
        .handle_slot_event(SlotEvent::Exited {
            identity: actual,
            exit: WorkerExit::Crash,
            status: exit_status(1),
        })
        .await;
    runtime.maintain_runtime().await;

    assert_eq!(
        runtime.pool.shutdown_snapshot().phase,
        ShutdownPhase::Stopped
    );
    assert!(matches!(
        runtime.completed_shutdown,
        Some(ShutdownCompletion::Failure(_))
    ));
}

#[tokio::test]
async fn confirmed_exact_exit_resolves_prior_stop_failure() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(identity).expect("ready worker");
    let operation = OperationId(7);
    let intent = StopIntent {
        operation,
        expected: identity,
        grace: Duration::ZERO,
        exit: WorkerExit::Crash,
    };
    let mut stopping = BTreeMap::from([(identity.into(), stop_record(intent))]);
    let mut failures = FailureLedger::default();
    failures.record(
        operation,
        FailureSubject::Worker(identity),
        "prior stop failed".to_string(),
    );
    let slots = BTreeMap::new();
    let mut cancellations = BTreeMap::new();
    let mut idle_since = BTreeMap::new();
    let mut pending_spawns = BTreeMap::new();
    let mut operations = OperationAllocator::default();

    handle_slot_event::<()>(
        SlotEvent::Exited {
            identity,
            exit: WorkerExit::Crash,
            status: exit_status(1),
        },
        SlotEventContext {
            pool: &mut pool,
            slots: &slots,
            active_cancellations: &mut cancellations,
            idle_since: &mut idle_since,
            stopping: &mut stopping,
            pending_spawns: &mut pending_spawns,
            stop_failures: &mut failures,
            operations: &mut operations,
            accepted_spawn: None,
        },
    )
    .await;

    assert!(stopping.is_empty());
    assert!(failures.is_empty());
    assert!(failures.public_failures().is_empty());
    assert_eq!(
        pool.status().next().expect("stopped worker").state,
        WorkerState::Dead
    );
}

#[tokio::test]
async fn exact_worker_exit_fact_precedes_the_resulting_status_fact() {
    let config = test_config();
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(identity).expect("ready worker");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let (facts, mut subscriber) =
        fact_channel(NonZeroUsize::new(8).expect("fact capacity")).expect("test fact channel");
    runtime.facts = facts;

    runtime
        .handle_slot_event(SlotEvent::Exited {
            identity,
            exit: WorkerExit::Crash,
            status: exit_status(1),
        })
        .await;
    publish_status_if_changed(
        &runtime.status_tx,
        &runtime.facts,
        &runtime.pool,
        &runtime.background_failures,
        &runtime.snapshot_origin,
        &test_streams(),
    );

    assert_eq!(
        subscriber.try_receive(),
        Ok(crate::HostFact::WorkerExited {
            identity,
            exit: WorkerExit::Crash,
        })
    );
    assert!(matches!(
        subscriber.try_receive(),
        Ok(crate::HostFact::WorkerChanged(worker)) if worker.state == WorkerState::Dead
    ));
}

#[test]
fn cleanup_worker_exit_fact_precedes_the_resulting_status_fact() {
    let config = test_config();
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(identity).expect("ready worker");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let (facts, mut subscriber) =
        fact_channel(NonZeroUsize::new(8).expect("fact capacity")).expect("test fact channel");
    runtime.facts = facts;

    runtime.reconcile_slot_exit(0, Some(identity), Some(identity.generation()), None);
    publish_status_if_changed(
        &runtime.status_tx,
        &runtime.facts,
        &runtime.pool,
        &runtime.background_failures,
        &runtime.snapshot_origin,
        &test_streams(),
    );

    assert_eq!(
        subscriber.try_receive(),
        Ok(crate::HostFact::WorkerExited {
            identity,
            exit: WorkerExit::Crash,
        })
    );
    assert!(matches!(
        subscriber.try_receive(),
        Ok(crate::HostFact::WorkerChanged(worker)) if worker.state == WorkerState::Dead
    ));
}

#[tokio::test]
async fn failed_spawn_cleanup_success_resolves_only_its_operation() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
    pool.retain_failed_start(0, NonZeroU64::MIN, None)
        .expect("retained failed spawn");
    let slots = BTreeMap::new();
    let mut stopping = BTreeMap::new();
    let mut cancellations = BTreeMap::new();
    let mut idle_since = BTreeMap::new();
    let mut pending_spawns = BTreeMap::new();
    let unrelated = OperationId(8);
    let cleanup = OperationId(9);
    let synthetic = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    let mut failures = FailureLedger::default();
    failures.record(
        unrelated,
        FailureSubject::SlotTask(u32::MAX),
        "unrelated".to_string(),
    );
    failures.record(
        cleanup,
        FailureSubject::Worker(synthetic),
        "cleanup".to_string(),
    );
    let mut operations = OperationAllocator::default();

    handle_slot_event::<()>(
        SlotEvent::FailedSpawnReaped {
            operation: cleanup,
            slot_id: 0,
            generation: NonZeroU64::MIN,
            result: Ok(()),
            child_live: false,
        },
        SlotEventContext {
            pool: &mut pool,
            slots: &slots,
            active_cancellations: &mut cancellations,
            idle_since: &mut idle_since,
            stopping: &mut stopping,
            pending_spawns: &mut pending_spawns,
            stop_failures: &mut failures,
            operations: &mut operations,
            accepted_spawn: None,
        },
    )
    .await;

    assert_eq!(pool.status().next().expect("slot").state, WorkerState::Dead);
    assert!(
        failures
            .0
            .values()
            .any(|failure| failure.operation == unrelated)
    );
    assert!(
        !failures
            .0
            .values()
            .any(|failure| failure.operation == cleanup)
    );
}

#[tokio::test(start_paused = true)]
async fn a_recycled_worker_that_a_shutdown_does_not_replace_is_reported_as_retired() {
    let config = test_config();
    let mut pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(identity).expect("ready");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let mut facts = runtime.facts.subscribe();
    let _ = runtime.transition_shutdown(ShutdownRequest::forced(None));

    runtime
        .handle_slot_event(SlotEvent::Stopped {
            operation: None,
            identity,
            exit: WorkerExit::Recycled,
            result: Ok(()),
            status: Some(exit_status(0)),
        })
        .await;

    let exit = loop {
        if let crate::HostFact::WorkerExited { exit, .. } = facts.receive().await.expect("a fact") {
            break exit;
        }
    };
    assert_eq!(exit, WorkerExit::Retired);
}

#[tokio::test]
async fn full_stop_channel_remains_retryable() {
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    let (sender, mut receiver) = mpsc::channel::<SlotCommand<()>>(1);
    sender
        .try_send(SlotCommand::Stop {
            operation: OperationId(99),
            expected: identity,
            deadline: immediate_stop_deadline(),
            exit: WorkerExit::Recycled,
        })
        .expect("fill channel");
    let slots = BTreeMap::from([(0, sender)]);
    let mut stopping = BTreeMap::new();
    let intent = StopIntent {
        operation: OperationId(1),
        expected: identity,
        grace: Duration::ZERO,
        exit: WorkerExit::Recycled,
    };

    assert!(
        tokio::time::timeout(
            Duration::from_millis(10),
            send_stop(intent, &slots, &mut stopping)
        )
        .await
        .is_err()
    );
    assert!(!stopping.contains_key(&identity.into()));
    receiver.recv().await.expect("filled command");
    send_stop(intent, &slots, &mut stopping)
        .await
        .expect("retry");
    assert_eq!(
        stopping
            .get(&identity.into())
            .map(|record| record.intent.operation),
        Some(OperationId(1))
    );
}

#[tokio::test]
async fn later_force_shortens_an_in_flight_stop_without_replacing_its_attribution() {
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    let (sender, mut receiver) = mpsc::channel::<SlotCommand<()>>(1);
    let slots = BTreeMap::from([(0, sender)]);
    let mut stopping = BTreeMap::new();
    let first = StopIntent {
        operation: OperationId(1),
        expected: identity,
        grace: Duration::from_secs(30),
        exit: WorkerExit::Recycled,
    };
    send_stop(first, &slots, &mut stopping)
        .await
        .expect("initial stop");
    let SlotCommand::Stop {
        operation,
        exit,
        deadline,
        ..
    } = receiver.recv().await.expect("stop command")
    else {
        panic!("unexpected slot command");
    };
    let initial_deadline = *deadline.borrow();

    send_stop(
        StopIntent {
            operation: OperationId(2),
            expected: identity,
            grace: Duration::ZERO,
            exit: WorkerExit::Crash,
        },
        &slots,
        &mut stopping,
    )
    .await
    .expect("forced upgrade");

    let record = stopping.get(&identity.into()).expect("original stop");
    assert_eq!(record.intent.operation, operation);
    assert_eq!(record.intent.exit, exit);
    assert!(*deadline.borrow() < initial_deadline);

    let forced_deadline = *deadline.borrow();
    send_stop(first, &slots, &mut stopping)
        .await
        .expect("weaker repeat");
    assert_eq!(*deadline.borrow(), forced_deadline);
}

#[tokio::test]
async fn closed_stop_channel_records_one_terminal_failure_without_stranding_retry_state() {
    let identity = WorkerIdentity::new(2, NonZeroU64::MIN, NonZeroU32::MIN);
    let (sender, receiver) = mpsc::channel::<SlotCommand<()>>(1);
    drop(receiver);
    let slots = BTreeMap::from([(2, sender)]);
    let mut stopping = BTreeMap::new();
    let mut failures = FailureLedger::default();

    for operation in 1..=2 {
        let intent = StopIntent {
            operation: OperationId(operation),
            expected: identity,
            grace: Duration::ZERO,
            exit: WorkerExit::Recycled,
        };
        let error = send_stop(intent, &slots, &mut stopping)
            .await
            .expect_err("closed channel");
        error.record(intent, &mut failures);
        assert!(!stopping.contains_key(&identity.into()));
    }
    assert_eq!(failures.0.len(), 1);
    let failure = failures.0.values().next().expect("deduplicated failure");
    assert_eq!(failure.operation, OperationId(2));
    assert_eq!(failure.subject, FailureSubject::Worker(identity));
}

#[tokio::test]
async fn full_spawn_channel_remains_pending_until_capacity_returns() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    let (sender, mut receiver) = mpsc::channel(1);
    sender
        .try_send(SlotCommand::Stop {
            operation: OperationId(99),
            expected: identity,
            deadline: immediate_stop_deadline(),
            exit: WorkerExit::Recycled,
        })
        .expect("fill slot mailbox");
    let slots = BTreeMap::from([(0, sender)]);
    let generation = NonZeroU64::new(2).expect("generation");
    let intent = SpawnIntent {
        operation: OperationId(1),
        slot_id: 0,
        generation,
        due: None,
        sent: None,
        epoch: 0,
    };
    let mut pending = BTreeMap::from([(0, intent)]);

    flush_pending_spawns(
        &mut pool,
        &slots,
        &BTreeMap::new(),
        &mut pending,
        None,
        &TracedSlots::new(&BTreeMap::new()),
        &mut OperationAllocator::default(),
    );
    assert_eq!(pending.get(&0).expect("pending spawn").sent, None);
    receiver.recv().await.expect("filled command");
    flush_pending_spawns(
        &mut pool,
        &slots,
        &BTreeMap::new(),
        &mut pending,
        None,
        &TracedSlots::new(&BTreeMap::new()),
        &mut OperationAllocator::default(),
    );

    assert!(pending.get(&0).expect("in-flight spawn").sent.is_some());
    assert!(matches!(
        receiver.recv().await,
        Some(SlotCommand::Spawn {
            intent: actual,
            trace_configuration: None,
        }) if actual.operation == intent.operation && actual.generation == generation
    ));
}

/// A runtime whose only worker crashed and whose first replacement was sent to
/// the returned mailbox.
async fn crashed_runtime() -> (
    SupervisorRuntime<(), ()>,
    DeadlineSenders,
    mpsc::Receiver<SlotCommand<()>>,
) {
    let config = test_config_builder()
        .restart(RestartPolicy::OnCrash)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(identity).expect("ready worker");
    let (mut runtime, senders) = deadline_runtime(config, pool);
    let (slot, commands) = mpsc::channel(1);
    runtime.slots.insert(0, slot);
    runtime
        .handle_slot_event(SlotEvent::Exited {
            identity,
            exit: WorkerExit::Crash,
            status: exit_status(42),
        })
        .await;
    runtime.maintain_runtime().await;

    (runtime, senders, commands)
}

/// Takes the spawn the slot was sent, or `None` when it was sent nothing.
fn sent_spawn(commands: &mut mpsc::Receiver<SlotCommand<()>>) -> Option<SpawnIntent> {
    match commands.try_recv() {
        Ok(SlotCommand::Spawn { intent, .. }) => Some(intent),
        Ok(_) => panic!("the slot was sent something other than a spawn"),
        Err(_) => None,
    }
}

async fn fail_spawn(runtime: &mut SupervisorRuntime<(), ()>, spawn: SpawnIntent) {
    runtime
        .handle_slot_event(SlotEvent::SpawnFailed {
            operation: spawn.operation,
            slot_id: spawn.slot_id,
            generation: spawn.generation,
            error: RuntimeError::WorkerExitedBeforeReady(exit_status(3)),
            child_retained: false,
            retained: None,
        })
        .await;
    runtime.maintain_runtime().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_start_is_tried_again_after_a_growing_pause() {
    let (mut runtime, _senders, mut commands) = crashed_runtime().await;
    let mut spawn = sent_spawn(&mut commands).expect("first replacement");

    for pause in [100, 200, 400].map(Duration::from_millis) {
        fail_spawn(&mut runtime, spawn).await;
        assert_eq!(
            sent_spawn(&mut commands).map(|spawn| spawn.generation),
            None
        );
        assert_eq!(
            runtime.next_deadline(),
            Some(tokio::time::Instant::now() + pause)
        );

        tokio::time::advance(pause).await;
        runtime.maintain_runtime().await;
        let retry = sent_spawn(&mut commands).expect("another start");
        assert_eq!(retry.generation.get(), spawn.generation.get() + 1);
        assert_eq!(
            runtime.pool.status().next().expect("slot").state,
            WorkerState::Starting
        );
        spawn = retry;
    }
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_ends_the_pause_before_a_start_without_a_failure() {
    let (mut runtime, _senders, mut commands) = crashed_runtime().await;
    let spawn = sent_spawn(&mut commands).expect("first replacement");
    fail_spawn(&mut runtime, spawn).await;

    runtime
        .transition_shutdown(ShutdownRequest::graceful().build().expect("shutdown"))
        .expect("shutdown accepted");
    runtime.maintain_runtime().await;

    assert!(matches!(
        runtime.completed_shutdown,
        Some(ShutdownCompletion::Success(_))
    ));
    assert_eq!(
        sent_spawn(&mut commands).map(|spawn| spawn.generation),
        None
    );
}

/// Asks for a roll and waits until it may replace workers.
async fn begin_roll(
    runtime: &mut SupervisorRuntime<(), ()>,
) -> oneshot::Receiver<Result<RollOutcome, RollError>> {
    let (result, answer) = oneshot::channel();
    runtime.begin_roll(RollRequest::default(), result);
    while !runtime.pool.is_replacing() {
        runtime.receive_once().await;
    }
    runtime.maintain_runtime().await;

    answer
}

#[tokio::test(start_paused = true)]
async fn a_roll_starts_a_waiting_slot_at_once_and_ends_when_that_start_fails() {
    let (mut runtime, _senders, mut commands) = crashed_runtime().await;
    let mut spawn = sent_spawn(&mut commands).expect("first replacement");
    for pause in [100, 200].map(Duration::from_millis) {
        fail_spawn(&mut runtime, spawn).await;
        tokio::time::advance(pause).await;
        runtime.maintain_runtime().await;
        spawn = sent_spawn(&mut commands).expect("another start");
    }
    fail_spawn(&mut runtime, spawn).await;
    let asked = tokio::time::Instant::now();

    let mut answer = begin_roll(&mut runtime).await;

    let rolled = sent_spawn(&mut commands).expect("a start for the roll");
    assert_eq!(tokio::time::Instant::now(), asked, "no pause before it");
    assert!(answer.try_recv().is_err(), "the roll waits for the start");
    fail_spawn(&mut runtime, rolled).await;
    assert!(matches!(
        answer.try_recv(),
        Ok(Err(RollError::ReplacementFailed { slot: Some(0), .. }))
    ));
    assert_eq!(
        runtime.next_deadline(),
        Some(tokio::time::Instant::now() + Duration::from_millis(100)),
        "the pauses begin again after a roll"
    );
}

#[tokio::test(start_paused = true)]
async fn a_start_from_before_a_roll_that_fails_is_tried_again_by_the_roll() {
    let (mut runtime, _senders, mut commands) = crashed_runtime().await;
    let earlier = sent_spawn(&mut commands).expect("first replacement");
    let mut answer = begin_roll(&mut runtime).await;
    assert_eq!(
        sent_spawn(&mut commands).map(|spawn| spawn.generation),
        None
    );

    fail_spawn(&mut runtime, earlier).await;

    assert!(answer.try_recv().is_err(), "the roll goes on");
    let rolled = sent_spawn(&mut commands).expect("a start for the roll");
    assert!(rolled.generation > earlier.generation);
    fail_spawn(&mut runtime, rolled).await;
    assert!(matches!(
        answer.try_recv(),
        Ok(Err(RollError::ReplacementFailed { slot: Some(0), .. }))
    ));
}

#[tokio::test]
async fn a_failed_start_reaped_as_its_slot_ends_is_no_stop_failure() {
    let (mut runtime, _senders, mut commands) = crashed_runtime().await;
    let spawn = sent_spawn(&mut commands).expect("first replacement");
    runtime
        .handle_slot_event(SlotEvent::SpawnFailed {
            operation: spawn.operation,
            slot_id: 0,
            generation: spawn.generation,
            error: RuntimeError::StartupTimeout,
            child_retained: true,
            retained: None,
        })
        .await;
    assert!(!runtime.stop_failures.is_empty());

    runtime.reconcile_slot_exit(0, None, Some(spawn.generation), None);

    assert!(runtime.stop_failures.is_empty());
}

#[tokio::test(start_paused = true)]
async fn every_exit_and_failed_start_is_logged_with_its_exit_code() {
    let logged = LoggedEvents::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(logged.clone()));
    let (mut runtime, _senders, mut commands) = crashed_runtime().await;
    let spawn = sent_spawn(&mut commands).expect("first replacement");
    fail_spawn(&mut runtime, spawn).await;

    assert_eq!(
        logged.lines(),
        [
            "WARN ripht::worker worker 0 exited event=worker.exited slot_id=0 generation=1 pid=1 exit_code=42",
            "WARN ripht::worker worker 0 failed to start: the worker exited before it was ready (exit status: 3) \
             event=worker.start_failed slot_id=0 generation=2 exit_code=3 retry_in_ms=100",
        ]
    );
}

/// The worker events logged while it is the subscriber, one line each.
#[derive(Clone, Default)]
struct LoggedEvents(Arc<std::sync::Mutex<Vec<String>>>);

impl LoggedEvents {
    fn lines(&self) -> Vec<String> {
        self.0.lock().expect("logged events").clone()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LoggedEvents {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut line = LoggedLine::default();
        event.record(&mut line);
        let metadata = event.metadata();
        self.0.lock().expect("logged events").push(format!(
            "{} {} {}{}",
            metadata.level(),
            metadata.target(),
            line.message,
            line.fields
        ));
    }
}

#[derive(Default)]
struct LoggedLine {
    message: String,
    fields: String,
}

impl tracing::field::Visit for LoggedLine {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields += &format!(" {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.fields += &format!(" {}={value}", field.name());
    }
}

#[tokio::test]
async fn failed_shutdown_completion_is_stable_for_every_waiter() {
    let completion = ShutdownCompletion::Failure(vec![(4, "stop failed".to_string())]);
    for _ in 0..2 {
        let (sender, receiver) = oneshot::channel();
        completion.send(sender);
        assert!(matches!(
            receiver.await.expect("completion"),
            Err(RuntimeError::StopFailures(failures)) if failures == vec![(4, "stop failed".to_string())]
        ));
    }
}

#[tokio::test]
async fn failed_shutdown_finalizes_after_later_successful_reap() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(identity).expect("ready worker");
    pool.request_shutdown_at(ShutdownRequest::forced(None), std::time::Instant::now())
        .expect("forced shutdown");

    let failures = vec![(0, "stop failed".to_string())];
    let mut failure_ledger = FailureLedger::default();
    failure_ledger.record(
        OperationId(1),
        FailureSubject::Worker(identity),
        "stop failed".to_string(),
    );
    let mut completion = None;
    pool.worker_exited(identity, WorkerExit::Clean)
        .expect("later successful reap");
    let mut waiters = Vec::new();
    let mut abandoned_request_ids = Vec::new();
    let snapshot = finalize_shutdown_lifecycle(&mut pool, &mut abandoned_request_ids);
    publish_terminal_shutdown(
        snapshot,
        &mut completion,
        &mut waiters,
        &abandoned_request_ids,
        &failure_ledger,
    );

    assert_eq!(pool.shutdown_snapshot().phase, ShutdownPhase::Stopped);
    for _ in 0..2 {
        let (sender, receiver) = oneshot::channel();
        completion.as_ref().expect("completion").send(sender);
        assert!(matches!(
            receiver.await.expect("completion"),
            Err(RuntimeError::StopFailures(actual)) if actual == failures
        ));
    }
}

#[tokio::test]
async fn graceful_shutdown_publishes_after_control_already_reaches_stopped() {
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::MIN)
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config");
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
    pool.mark_ready(identity).expect("ready worker");
    pool.request_shutdown_at(
        ShutdownRequest::graceful().build().expect("shutdown"),
        std::time::Instant::now(),
    )
    .expect("graceful shutdown");
    pool.worker_exited(identity, WorkerExit::Clean)
        .expect("worker reap");

    assert_eq!(
        pool.advance_shutdown(Duration::ZERO).phase,
        ShutdownPhase::Stopped
    );

    let mut completion = None;
    let (waiter, receiver) = oneshot::channel();
    let mut waiters = vec![waiter];
    let mut abandoned_request_ids = Vec::new();
    let snapshot = finalize_shutdown_lifecycle(&mut pool, &mut abandoned_request_ids);
    publish_terminal_shutdown(
        snapshot,
        &mut completion,
        &mut waiters,
        &abandoned_request_ids,
        &FailureLedger::default(),
    );

    assert!(matches!(
        receiver.await.expect("completion"),
        Ok(ShutdownOutcome { snapshot, abandoned_request_ids })
            if snapshot.phase == ShutdownPhase::Stopped && abandoned_request_ids.is_empty()
    ));
    assert!(matches!(completion, Some(ShutdownCompletion::Success(_))));
}

#[tokio::test(start_paused = true)]
async fn forced_shutdown_finalizes_a_worker_that_has_no_process_yet() {
    let config = test_config();
    let pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let status = runtime.pool.status().next().cloned().expect("slot status");

    assert_eq!(status.state, WorkerState::Starting);
    assert_eq!(status.pid, None);

    runtime
        .transition_shutdown(ShutdownRequest::forced(Some("forced".to_string())))
        .expect("forced shutdown");
    runtime.maintain_runtime().await;

    assert!(
        runtime.completed_shutdown.is_some(),
        "a slot with no process identity must not hold the forced shutdown open"
    );
    assert!(!runtime.pool.has_owned_workers());
}

#[tokio::test(start_paused = true)]
async fn terminal_snapshot_seals_the_background_failure_aggregate() {
    let config = test_config();
    let pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    let (mut runtime, _senders) = deadline_runtime(config, pool);
    let status = runtime.status_tx.subscribe();
    assert!(runtime.background_failures.record());

    runtime
        .transition_shutdown(ShutdownRequest::forced(Some("forced".to_string())))
        .expect("forced shutdown");
    runtime.maintain_runtime().await;

    assert!(runtime.completed_shutdown.is_some());
    let HostSnapshotPublication::Snapshot(snapshot) = &*status.borrow() else {
        panic!("terminal snapshot was not published");
    };
    let cursor = snapshot.cursor().clone();
    assert_eq!(snapshot.phase(), ShutdownPhase::Stopped);
    assert!(snapshot.phase().is_terminal());
    assert_eq!(snapshot.background_failures(), 1);

    assert!(!runtime.background_failures.record());
    publish_status_if_changed(
        &runtime.status_tx,
        &runtime.facts,
        &runtime.pool,
        &runtime.background_failures,
        &runtime.snapshot_origin,
        &test_streams(),
    );
    let HostSnapshotPublication::Snapshot(snapshot) = &*status.borrow() else {
        panic!("terminal snapshot was not preserved");
    };
    assert_eq!(snapshot.cursor(), &cursor);
    assert_eq!(snapshot.background_failures(), 1);
}

#[tokio::test(start_paused = true)]
async fn draining_shutdown_still_waits_for_a_worker_that_has_no_process_yet() {
    let config = test_config();
    let mut pool = WorkerPool::from_fixed(config.clone()).expect("fixed pool");
    pool.admit_reserved(Job {
        request_id: 1,
        payload: deadline_work(tokio::time::Instant::now() + Duration::from_secs(30)),
    })
    .expect("admitted job");
    let (mut runtime, _senders) = deadline_runtime(config, pool);

    runtime
        .transition_shutdown(
            ShutdownRequest::graceful()
                .drain(Duration::from_secs(10))
                .build()
                .expect("shutdown request"),
        )
        .expect("graceful shutdown");
    runtime.maintain_runtime().await;

    assert_eq!(
        runtime.pool.shutdown_snapshot().phase,
        ShutdownPhase::Draining
    );
    assert!(
        runtime.completed_shutdown.is_none(),
        "a starting worker may still serve admitted work while draining"
    );
}

fn recycle_config() -> PoolConfig {
    PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::new(10).expect("request limit"))
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(1))
        .restart(RestartPolicy::Never)
        .build()
        .expect("pool config")
}

/// A runtime whose only worker holds the lease for request 7.
fn leased_runtime() -> (SupervisorRuntime<(), ()>, DeadlineSenders, WorkerIdentity) {
    let config = recycle_config();
    let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);

    pool.mark_ready(identity).expect("ready worker");
    pool.admit_reserved(Job {
        request_id: 7,
        payload: deadline_work(tokio::time::Instant::now() + Duration::from_secs(1)),
    })
    .expect("admitted request");
    pool.lease_next(0).expect("lease").expect("leased request");

    let (runtime, senders) = deadline_runtime(config, pool);

    (runtime, senders, identity)
}

async fn recycle_answer(
    runtime: &mut SupervisorRuntime<(), ()>,
    identity: WorkerIdentity,
    request_id: u64,
) -> HostDecision {
    let (result, response) = oneshot::channel();

    runtime
        .handle_control(Some(ControlCommand::RecycleWorker {
            request_id,
            identity,
            result,
        }))
        .await;

    response.await.expect("the reducer answered")
}

/// The slot that owns the asking worker is busy running the asking request, so
/// the reducer cannot wait for it. A full slot channel is the observable form
/// of a busy slot: any send to it that awaits stalls past the timeout.
#[tokio::test]
async fn a_recycle_request_is_answered_while_the_slot_channel_is_full() {
    let (mut runtime, _senders, identity) = leased_runtime();
    let (slot, _commands) = mpsc::channel::<SlotCommand<()>>(1);

    slot.try_send(SlotCommand::Stop {
        operation: OperationId(99),
        expected: identity,
        deadline: immediate_stop_deadline(),
        exit: WorkerExit::Recycled,
    })
    .expect("fill the slot channel");
    runtime.slots.insert(0, slot);

    let (result, response) = oneshot::channel();
    let handled = tokio::time::timeout(
        Duration::from_millis(1),
        runtime.handle_control(Some(ControlCommand::RecycleWorker {
            request_id: 7,
            identity,
            result,
        })),
    )
    .await;

    assert!(handled.is_ok(), "the reducer waited on the busy slot");
    assert_eq!(
        response.await.expect("the reducer answered"),
        HostDecision::Accepted
    );
    assert_eq!(
        runtime.pool.status().next().expect("slot").state,
        WorkerState::Leased,
        "the worker keeps running the request that asked"
    );
}

#[tokio::test]
async fn a_recycle_request_for_a_stale_worker_or_request_is_refused_and_marks_nothing() {
    let (mut runtime, _senders, identity) = leased_runtime();
    let stale = WorkerIdentity::new(0, NonZeroU64::new(2).expect("generation"), identity.pid());

    for (asked, request_id) in [(stale, 7), (identity, 8)] {
        assert_eq!(
            recycle_answer(&mut runtime, asked, request_id).await,
            HostDecision::Refused {
                reason: HostRefusal::StaleIdentity
            }
        );
    }

    assert_eq!(
        runtime.pool.complete(identity, 7),
        Ok(CompletionAction::Reuse),
        "the refused requests left no recycle mark"
    );
}

#[tokio::test]
async fn a_recycle_request_after_cancellation_starts_is_refused() {
    let (mut runtime, _senders, identity) = leased_runtime();

    runtime
        .transition_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .expect("forced shutdown");

    assert_eq!(
        recycle_answer(&mut runtime, identity, 7).await,
        HostDecision::Refused {
            reason: HostRefusal::ShuttingDown
        }
    );
}

/// The whole path from the request to the fact: the reducer accepts the mark,
/// the request finishing stops the worker with the recycle exit, and the exit
/// fact carries that reason. A restart policy of never does not restart a
/// crash, so a replacement here can only come from the recycle.
#[tokio::test]
async fn a_recycle_request_finishing_stops_the_worker_and_reports_the_recycle_exit() {
    let (mut runtime, _senders, identity) = leased_runtime();
    let (slot, mut commands) = mpsc::channel::<SlotCommand<()>>(1);
    let (facts, mut subscriber) =
        fact_channel(NonZeroUsize::new(8).expect("fact capacity")).expect("test fact channel");

    runtime.slots.insert(0, slot);
    runtime.facts = facts;

    assert_eq!(
        recycle_answer(&mut runtime, identity, 7).await,
        HostDecision::Accepted
    );

    let (completion, completed) = oneshot::channel();

    runtime
        .handle_slot_event(SlotEvent::RequestFinished {
            identity,
            request_id: 7,
            result: Ok(()),
            status: None,
            completion,
            observer: None,
        })
        .await;

    assert!(matches!(completed.await, Ok(Ok(()))));

    let Some(SlotCommand::Stop {
        operation,
        expected,
        exit,
        ..
    }) = commands.recv().await
    else {
        panic!("completion did not stop the worker");
    };

    assert_eq!(expected, identity);
    assert_eq!(exit, WorkerExit::Recycled);

    runtime
        .handle_slot_event(SlotEvent::Stopped {
            operation: Some(operation),
            identity,
            exit,
            result: Ok(()),
            status: Some(exit_status(0)),
        })
        .await;

    assert_eq!(
        subscriber.try_receive(),
        Ok(crate::HostFact::WorkerExited {
            identity,
            exit: WorkerExit::Recycled,
        })
    );

    let replacement = runtime.pending_spawns.get(&0).expect("replacement spawn");

    assert_eq!(replacement.generation.get(), 2);
}

/// The supervisor owns the pool, the pool owns queued work, and queued work
/// carries a host request port. If that port held a strong control sender the
/// supervisor would be keeping its own channel open, and dropping every handle
/// to the host would never begin cleanup.
#[tokio::test]
async fn queued_work_holding_a_host_port_does_not_keep_the_control_channel_open() {
    let config = recycle_config();
    let pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
    let (mut runtime, senders) = deadline_runtime(config, pool);
    let listener_stop = Arc::new(std::sync::Mutex::new(None));
    let (_status_tx, status) = watch::channel(host_status(&runtime.pool));
    let port = HostRequestPort::new(
        &senders.control,
        &listener_stop,
        status,
        Duration::from_secs(1),
        HostCalls::default(),
    );
    let mut work = deadline_work(tokio::time::Instant::now() + Duration::from_secs(60));

    work.host_port = Some(port);
    runtime
        .pool
        .admit_reserved(Job {
            request_id: 1,
            payload: work,
        })
        .expect("queued request");

    drop(senders.control);
    drop(senders.admission);

    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(1), runtime.receive_once())
            .await
            .expect("the supervisor observed the closed channels");
    }

    assert!(!runtime.control_open);
    assert!(!runtime.admission_open);

    runtime.maintain_runtime().await;

    assert!(
        matches!(
            runtime.pool.shutdown_snapshot().phase,
            ShutdownPhase::Forced | ShutdownPhase::Stopped
        ),
        "dropping every handle begins forced cleanup while work is still queued"
    );
}

async fn shutdown_answer(
    runtime: &mut SupervisorRuntime<(), ()>,
    request: ShutdownRequest,
    scope: ShutdownScope,
) -> crate::ShutdownSnapshot {
    let (result, response) = oneshot::channel();

    runtime
        .handle_control(Some(ControlCommand::RequestShutdown {
            request,
            scope,
            result,
        }))
        .await;

    response
        .await
        .expect("the reducer answered")
        .expect("shutdown answer")
}

/// A shutdown that begins after a drain read the phase as running still finds
/// the scope on the command: it leaves the operator's reason and deadlines as
/// they are.
#[tokio::test]
async fn a_while_running_shutdown_does_not_change_one_that_has_begun() {
    let (mut runtime, _senders, _identity) = leased_runtime();
    let operator = ShutdownRequest::graceful()
        .reason("deploy")
        .drain(Duration::from_secs(300))
        .deadline(Duration::from_secs(600))
        .build()
        .expect("ordered deadlines");
    let php = ShutdownRequest::graceful()
        .reason("php host drain")
        .drain(Duration::from_secs(1))
        .deadline(Duration::from_secs(2))
        .build()
        .expect("ordered deadlines");
    let begun = shutdown_answer(&mut runtime, operator, ShutdownScope::Any).await;

    assert_eq!(begun.phase, ShutdownPhase::Draining);

    let answer = shutdown_answer(&mut runtime, php, ShutdownScope::WhileRunning).await;

    assert_eq!(answer.phase, ShutdownPhase::Draining);
    assert_eq!(answer.reason.as_deref(), Some("deploy"));
    assert_eq!(answer.soft_deadline, Some(Duration::from_secs(300)));
    assert_eq!(answer.hard_deadline, Some(Duration::from_secs(600)));
    assert_eq!(answer.revision, begun.revision, "no transition ran");
}

#[tokio::test]
async fn a_while_running_shutdown_reports_a_later_phase_without_changing_it() {
    let (mut runtime, _senders, _identity) = leased_runtime();
    let forced = shutdown_answer(
        &mut runtime,
        ShutdownRequest::forced(Some("urgent".to_string())),
        ShutdownScope::Any,
    )
    .await;
    let graceful = ShutdownRequest::graceful()
        .drain(Duration::from_secs(9))
        .build()
        .expect("ordered deadlines");
    let answer = shutdown_answer(&mut runtime, graceful, ShutdownScope::WhileRunning).await;

    assert_eq!(answer, forced);
}

#[tokio::test]
async fn a_while_running_shutdown_begins_a_shutdown_that_has_not() {
    let (mut runtime, _senders, _identity) = leased_runtime();
    let php = ShutdownRequest::graceful()
        .reason("php host drain")
        .drain(Duration::from_secs(1))
        .deadline(Duration::from_secs(2))
        .build()
        .expect("ordered deadlines");
    let answer = shutdown_answer(&mut runtime, php, ShutdownScope::WhileRunning).await;

    assert_eq!(answer.phase, ShutdownPhase::Draining);
    assert_eq!(answer.reason.as_deref(), Some("php host drain"));
    assert_eq!(answer.soft_deadline, Some(Duration::from_secs(1)));
}
