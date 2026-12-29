use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ripht_host::{
    AdmissionError, FrameBytes, HostFact, HostRuntime, HostSnapshotChange, PhpResponseEvent,
    PoolConfig, PoolConfigBuilder, ProcessModel, ResolverConfig, RollError, RollOutcome,
    RollRequest, RuntimeAdapter, RuntimeError, ServeResolver, ShutdownPhase, ShutdownRequest,
    WorkerCommand, WorkerControlAction, WorkerCount, WorkerMemoryPolicy, WorkerRequestControl,
    WorkerRuntimeIdentity, WorkerState, WorkerStatus, WorkerStopReason,
};
use serde::Serialize;
use sysinfo::{Pid as SystemPid, ProcessesToUpdate, System};
use tempfile::TempDir;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

#[derive(Clone, Serialize)]
struct TestInit {
    application: String,
}

struct ControlAdapter {
    action: WorkerControlAction,
    body: Vec<u8>,
    observed: Option<Arc<Mutex<Option<WorkerRequestControl>>>>,
}

impl ControlAdapter {
    fn new(action: WorkerControlAction) -> Self {
        Self {
            action,
            body: Vec::new(),
            observed: None,
        }
    }

    fn capturing(
        action: WorkerControlAction,
        observed: Arc<Mutex<Option<WorkerRequestControl>>>,
    ) -> Self {
        Self {
            action,
            body: Vec::new(),
            observed: Some(observed),
        }
    }
}

impl RuntimeAdapter<String> for ControlAdapter {
    type Payload = TestRequest;
    type Response = String;

    fn project(&mut self, path: String) -> Result<Self::Payload, RuntimeError> {
        Ok(TestRequest { path })
    }

    fn accepts_control(&self) -> bool {
        true
    }

    fn control(&mut self, control: WorkerRequestControl) -> Result<(), RuntimeError> {
        let action = self.action;

        if let Some(observed) = &self.observed {
            *observed.lock().expect("observed control") = Some(control.clone());
        }

        tokio::spawn(async move {
            control.send(action).await.expect("worker control send");
        });

        Ok(())
    }

    fn emit(&mut self, frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if let PhpResponseEvent::Body { bytes } = frame {
            self.body.extend_from_slice(bytes);
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        String::from_utf8(self.body).map_err(|error| {
            RuntimeError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })
    }
}

#[derive(Serialize)]
struct TestRequest {
    path: String,
}

impl FrameBytes for TestRequest {}

struct TextAdapter {
    body: Vec<u8>,
}

impl TextAdapter {
    fn new() -> Self {
        Self { body: Vec::new() }
    }
}

impl RuntimeAdapter<String> for TextAdapter {
    type Payload = TestRequest;
    type Response = String;

    fn project(&mut self, path: String) -> Result<Self::Payload, RuntimeError> {
        Ok(TestRequest { path })
    }

    fn emit(&mut self, frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if let PhpResponseEvent::Body { bytes } = frame {
            self.body.extend_from_slice(bytes);
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        String::from_utf8(self.body).map_err(|error| {
            RuntimeError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })
    }
}

fn command(mode: &str, marker: &Path) -> WorkerCommand {
    static FIRST_RUN: std::sync::Once = std::sync::Once::new();
    let program = env!("CARGO_BIN_EXE_ripht-host-smoke");

    // macOS checks a new executable on its first run, which can outlast a start limit.
    FIRST_RUN.call_once(|| {
        std::process::Command::new(program)
            .output()
            .expect("run the smoke program");
    });

    WorkerCommand::new(PathBuf::from(program))
        .expect("absolute smoke command")
        .arg("--worker")
        .arg(mode)
        .arg(marker.as_os_str())
}

fn config(
    workers: u32,
    queue: u32,
    max_requests: u32,
    request_timeout: Duration,
    startup_timeout: Duration,
) -> PoolConfig {
    config_builder(
        workers,
        queue,
        max_requests,
        request_timeout,
        startup_timeout,
    )
    .build()
    .expect("pool config")
}

fn config_builder(
    workers: u32,
    queue: u32,
    max_requests: u32,
    request_timeout: Duration,
    startup_timeout: Duration,
) -> PoolConfigBuilder {
    PoolConfig::builder(WorkerCount::Fixed(
        NonZeroU32::new(workers).expect("workers"),
    ))
    .queue(NonZeroU32::new(queue).expect("queue"))
    .max_requests(NonZeroU32::new(max_requests).expect("max requests"))
    .request_timeout(request_timeout)
    .startup_timeout(startup_timeout)
    .shutdown_grace(Duration::from_millis(50))
    .process_model(ProcessModel::Exec)
}

fn resolver(temp: &TempDir) -> ServeResolver {
    let public = temp.path().join("public");

    std::fs::create_dir_all(&public).expect("public root");
    std::fs::write(public.join("index.php"), "<?php").expect("entry");

    ServeResolver::new(temp.path(), &ResolverConfig::default()).expect("resolver")
}

fn init(application: impl Into<String>) -> TestInit {
    TestInit {
        application: application.into(),
    }
}

async fn stop(runtime: &HostRuntime<TestInit, TestRequest>) {
    let outcome = runtime
        .shutdown(ShutdownRequest::forced(Some("test cleanup".to_string())))
        .await
        .expect("shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
}

#[tokio::test]
async fn worker_runtime_identity_mismatch_rejects_startup() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("marker");
    let command = command("normal", &marker)
        .env("RIPHT_SMOKE_RUNTIME_FINGERPRINT", "actual")
        .runtime_identity(
            WorkerRuntimeIdentity::try_new("expected", "smoke", Vec::new())
                .expect("valid test runtime identity"),
        );

    let result = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command],
        init("runtime identity"),
        resolver(&temp),
    )
    .await;

    assert!(matches!(
        result,
        Err(RuntimeError::WorkerRuntimeMismatch { .. })
    ));
}

#[test]
fn a_command_requires_no_extensions_until_it_names_a_fingerprint() {
    let command = command("normal", Path::new("marker"));

    assert_eq!(command.expected_extension_fingerprint(), "");
    assert_eq!(
        command
            .extension_fingerprint("hello@1.0.0")
            .expected_extension_fingerprint(),
        "hello@1.0.0"
    );
}

#[tokio::test]
async fn worker_extension_fingerprint_mismatch_rejects_startup_and_reaps_the_worker() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("marker");
    let command = command("normal", &marker)
        .env("RIPHT_SMOKE_EXTENSIONS", "hello@1.0.0")
        .extension_fingerprint("hello@1.0.0;metrics@0.3.1");

    let result = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command],
        init("extension fingerprint"),
        resolver(&temp),
    )
    .await;

    match result {
        Err(error @ RuntimeError::ExtensionMismatch { .. }) => {
            assert!(matches!(
                &error,
                RuntimeError::ExtensionMismatch { expected, actual }
                    if expected == "hello@1.0.0;metrics@0.3.1" && actual == "hello@1.0.0"
            ));
            assert_eq!(
                error.to_string(),
                r#"worker extension mismatch: expected "hello@1.0.0;metrics@0.3.1", reported "hello@1.0.0""#
            );
        }
        Err(other) => panic!("unexpected startup error: {other}"),
        Ok(_) => panic!("startup accepted a worker with another extension fingerprint"),
    }

    assert_eq!(marker_pids(&marker).len(), 1);
    wait_until_all_reaped(&marker).await;
}

#[tokio::test]
async fn a_worker_reporting_no_extensions_is_refused_by_a_command_that_requires_one() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("marker");
    let command = command("normal", &marker).extension_fingerprint("hello@1.0.0");

    let result = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command],
        init("missing extension"),
        resolver(&temp),
    )
    .await;

    assert!(matches!(
        result,
        Err(RuntimeError::ExtensionMismatch { expected, actual })
            if expected == "hello@1.0.0" && actual.is_empty()
    ));
    wait_until_all_reaped(&marker).await;
}

#[tokio::test]
async fn worker_extension_fingerprint_that_matches_byte_for_byte_starts() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("marker");
    let command = command("normal", &marker)
        .env("RIPHT_SMOKE_EXTENSIONS", "hello@1.0.0;metrics@0.3.1")
        .extension_fingerprint("hello@1.0.0;metrics@0.3.1");
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command],
        init("matching extensions"),
        resolver(&temp),
    )
    .await
    .expect("a matching fingerprint starts");

    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn request_bound_control_sender_delivers_every_action() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = HostRuntime::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command("normal", &marker)],
        init("controls"),
        resolver(&temp),
    )
    .await
    .expect("runtime");

    for (action, expected) in [
        (WorkerControlAction::ClientClosed, "client_closed"),
        (WorkerControlAction::HostAbort, "host_abort"),
        (WorkerControlAction::DeadlineExceeded, "deadline_exceeded"),
    ] {
        let response = runtime
            .dispatch("/await-control".to_string(), ControlAdapter::new(action))
            .await
            .expect("controlled dispatch");

        assert_eq!(response, expected);
    }

    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn cooperative_control_does_not_extend_the_hard_request_deadline() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = HostRuntime::start(
        config(1, 1, 10, Duration::from_millis(80), Duration::from_secs(1)),
        vec![command("normal", &marker)],
        init("control-timeout"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let started = tokio::time::Instant::now();
    let result = runtime
        .dispatch(
            "/hang".to_string(),
            ControlAdapter::new(WorkerControlAction::HostAbort),
        )
        .await;

    assert!(matches!(result, Err(RuntimeError::RequestTimeout)));
    assert!(started.elapsed() < Duration::from_secs(1));

    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn request_control_is_inactive_after_request_done() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let observed = Arc::new(Mutex::new(None));
    let runtime = HostRuntime::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command("normal", &marker)],
        init("control-lifetime"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    runtime
        .dispatch(
            "/await-control".to_string(),
            ControlAdapter::capturing(WorkerControlAction::ClientClosed, Arc::clone(&observed)),
        )
        .await
        .expect("controlled dispatch");
    let control = observed
        .lock()
        .expect("observed control")
        .take()
        .expect("control handle");

    assert!(matches!(
        control.send(WorkerControlAction::HostAbort).await,
        Err(RuntimeError::RequestControlInactive)
    ));

    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn dispatches_concurrently_across_exact_slots() {
    let temp = TempDir::new().expect("tempdir");
    let (runtime, marker) = start_holding(&temp, 2).await;
    let requests = ["/hold"; 2].map(|path| spawn_dispatch(&runtime, path));

    wait_for_all_leased(&runtime).await;
    release(&marker);

    for request in requests {
        assert!(request.await.expect("request task").is_ok());
    }
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn bounded_fifo_refuses_excess_concurrent_admission() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
            config(1, 1, 10, Duration::from_secs(5), Duration::from_secs(1)),
            vec![command("normal", &marker)],
            init("bounded"),
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let active = spawn_dispatch(&runtime, "/hang");
    wait_for_state(&runtime, WorkerState::Leased).await;
    let queued = spawn_dispatch(&runtime, "/queued");
    wait_for_queue(&runtime, 1).await;
    let excess = runtime
        .dispatch("/excess".to_string(), TextAdapter::new())
        .await;

    assert!(matches!(
        excess,
        Err(RuntimeError::Admission(AdmissionError::QueueFull))
    ));
    stop(&runtime).await;
    assert!(active.await.expect("active task").is_err());
    assert!(queued.await.expect("queued task").is_err());
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn forced_shutdown_and_status_remain_responsive_during_work() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
            config(2, 2, 10, Duration::from_secs(30), Duration::from_secs(1)),
            vec![command("normal", &marker), command("normal", &marker)],
            init("responsive"),
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let first = spawn_dispatch(&runtime, "/hang");
    let second = spawn_dispatch(&runtime, "/hang");
    wait_for_all_leased(&runtime).await;

    let started = tokio::time::Instant::now();
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers().len(),
        2
    );
    stop(&runtime).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(first.await.expect("first task").is_err());
    assert!(second.await.expect("second task").is_err());
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn forced_shutdown_ignores_configured_long_worker_grace() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::new(10).expect("max requests"))
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_secs(30))
        .process_model(ProcessModel::Exec)
        .build()
        .expect("pool config");
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config,
        vec![command("ignore-eof", &marker)],
        init("forced zero grace"),
        resolver(&temp),
    )
    .await
    .expect("runtime");

    let started = tokio::time::Instant::now();
    let outcome = runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("forced shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn graceful_shutdown_publishes_completion_after_reaping_idle_worker() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command("normal", &marker)],
        init("graceful shutdown"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let request = ShutdownRequest::graceful()
        .build()
        .expect("graceful request");

    let outcome = tokio::time::timeout(Duration::from_secs(1), runtime.shutdown(request))
        .await
        .expect("graceful shutdown deadline")
        .expect("graceful shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert!(outcome.abandoned_request_ids.is_empty());
    assert_eq!(
        runtime.snapshot().expect("host snapshot").phase(),
        ShutdownPhase::Stopped
    );
    assert!(
        runtime
            .snapshot()
            .expect("host snapshot")
            .workers()
            .iter()
            .all(|worker| worker.pid.is_none())
    );
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn server_control_observes_and_stops_host_without_payload_types() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let (runtime, mut startup_facts) = HostRuntime::<TestInit, TestRequest>::start_with_facts(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command("normal", &marker)],
        init("server control"),
        resolver(&temp),
    )
    .await
    .expect("runtime");

    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), startup_facts.receive()).await,
        Ok(Ok(HostFact::WorkerChanged(_)))
    ));

    let control = runtime.control();
    let clone = control.clone();
    let mut facts = control.subscribe_facts();
    let snapshot = control.snapshot().expect("running snapshot");

    assert!(snapshot.admits_work());
    assert!(matches!(
        control.snapshot_after(snapshot.cursor()),
        Ok(HostSnapshotChange::Unchanged { .. })
    ));

    drop(runtime);
    drop(control);

    let requested = clone
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown request");
    let outcome = clone.wait_stopped().await.expect("stopped");

    assert_eq!(requested.phase, ShutdownPhase::Forced);
    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_eq!(
        clone.snapshot().expect("terminal snapshot").phase(),
        ShutdownPhase::Stopped
    );
    let shutdown_phase = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            match facts.receive().await {
                Ok(HostFact::ShutdownChanged(phase)) => break phase,
                Ok(_) => {}
                Err(error) => panic!("shutdown fact: {error}"),
            }
        }
    })
    .await
    .expect("shutdown fact deadline");

    assert_ne!(shutdown_phase, ShutdownPhase::Running);
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn startup_deadline_covers_blocked_init_write() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let result = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_millis(50)),
        vec![command("hang-ready", &marker)],
        init("x".repeat(2 * 1024 * 1024)),
        resolver(&temp),
    )
    .await;

    assert!(matches!(result, Err(RuntimeError::StartupTimeout)));
    wait_until_all_reaped(&marker).await;
}

#[tokio::test]
async fn partial_startup_failure_reaps_ready_slots() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let result = HostRuntime::<TestInit, TestRequest>::start(
        config(2, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command("normal", &marker), command("hang-ready", &marker)],
        init("partial startup"),
        resolver(&temp),
    )
    .await;

    assert!(matches!(result, Err(RuntimeError::StartupTimeout)));
    assert_eq!(marker_pids(&marker).len(), 2);
    wait_until_all_reaped(&marker).await;
}

#[tokio::test]
async fn request_deadline_covers_blocked_pipe_write() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = HostRuntime::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command("no-read-request", &marker)],
        init("blocked request"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    // The deadline starts at admission, before the 2 MiB payload is encoded;
    // seeing the lease proves it expired on the blocked write, not in the queue.
    let dispatch = runtime.dispatch("x".repeat(2 * 1024 * 1024), TextAdapter::new());
    let (result, ()) = tokio::join!(dispatch, wait_for_state(&runtime, WorkerState::Leased));

    assert!(matches!(result, Err(RuntimeError::RequestTimeout)));
    wait_for_generation(&runtime, 2).await;
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

/// Starts `path` on the only worker, leaves, and returns when that was.
async fn leave(
    runtime: &Arc<HostRuntime<TestInit, TestRequest>>,
    path: &str,
    after: Duration,
) -> Instant {
    let client = spawn_dispatch(runtime, path);
    wait_for_state(runtime, WorkerState::Leased).await;
    tokio::time::sleep(after).await;
    client.abort();
    client.await.expect_err("an aborted client");

    Instant::now()
}

#[tokio::test]
async fn a_request_whose_client_left_times_out_from_its_start() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let timeout = Duration::from_secs(1);
    let runtime = Arc::new(
        HostRuntime::start(
            config(1, 1, 10, timeout, Duration::from_secs(1)),
            vec![command("normal", &marker)],
            init("left timeout"),
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let mut facts = runtime.control().subscribe_facts();

    let left = leave(&runtime, "/hang", timeout / 2).await;
    let reason = loop {
        if let HostFact::WorkerExited { reason, .. } = facts.receive().await.expect("a fact") {
            break reason;
        }
    };

    assert_eq!(reason, Some(WorkerStopReason::RequestTimeout));
    assert!(left.elapsed() < timeout, "{:?}", left.elapsed());
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn a_forced_stop_ends_a_request_whose_client_left() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
            config(1, 1, 10, Duration::from_secs(30), Duration::from_secs(1)),
            vec![command("normal", &marker)],
            init("left stop"),
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );

    leave(&runtime, "/hang", Duration::ZERO).await;
    tokio::time::timeout(Duration::from_secs(10), stop(&runtime))
        .await
        .expect("a stop that does not wait for the request");
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn a_roll_and_a_drain_wait_for_a_request_whose_client_left() {
    for rolls in [true, false] {
        let temp = TempDir::new().expect("tempdir");
        let (runtime, marker) = start_holding(&temp, 1).await;
        let (client, _) = hold(&runtime, &marker).await;
        client.abort();
        client.await.expect_err("an aborted client");

        let replaced: Pin<Box<dyn Future<Output = ()>>> = if rolls {
            let roll = request_roll(&runtime).await;
            Box::pin(async move {
                roll.await.expect("roll");
            })
        } else {
            Box::pin(async {
                runtime.shutdown(drain()).await.expect("drain");
            })
        };
        let running = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(workers(&runtime)[0].state, WorkerState::Leased);
            release(&marker);
        };
        tokio::join!(replaced, running);

        assert_eq!(workers(&runtime)[0].request_count, 1, "roll: {rolls}");
        stop(&runtime).await;
        assert_all_reaped(&marker);
    }
}

#[tokio::test]
async fn hermetic_environment_survives_recycle_generation() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let explicit = command("normal", &marker).env("RIPHT_EXPLICIT", "visible");
    let runtime = HostRuntime::start(
        config(1, 2, 1, Duration::from_secs(1), Duration::from_secs(1)),
        vec![explicit],
        init("environment"),
        resolver(&temp),
    )
    .await
    .expect("runtime");

    for _ in 0..2 {
        let explicit = runtime
            .dispatch("/env/RIPHT_EXPLICIT".to_string(), TextAdapter::new())
            .await
            .expect("explicit env");
        let ambient = runtime
            .dispatch("/env/PATH".to_string(), TextAdapter::new())
            .await
            .expect("ambient env");

        assert_eq!(explicit, "RIPHT_EXPLICIT=visible");
        assert_eq!(ambient, "PATH=<missing>");
    }
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn an_idle_worker_that_exits_is_replaced_whatever_its_exit_code() {
    for mode in ["exit-once", "finish-once"] {
        let temp = TempDir::new().expect("tempdir");
        let marker = temp.path().join("pids");
        let runtime = HostRuntime::<TestInit, TestRequest>::start(
            config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
            vec![command(mode, &marker)],
            init("idle exit"),
            resolver(&temp),
        )
        .await
        .expect("runtime");

        wait_for_workers(&runtime, mode, |workers| {
            workers[0].generation.get() == 2 && workers[0].state == WorkerState::Idle
        })
        .await;
        stop(&runtime).await;
        assert_all_reaped(&marker);
    }
}

/// The shell starts the program and then becomes the worker.
#[cfg(unix)]
#[tokio::test]
async fn a_program_the_worker_started_ends_with_the_worker() {
    let temp = TempDir::new().expect("tempdir");
    let program = temp.path().join("program");
    let worker = WorkerCommand::new(PathBuf::from("/bin/sh"))
        .expect("absolute shell")
        .arg("-c")
        .arg(r#"sleep 30 >/dev/null 2>&1 & echo $! >"$0"; exec "$@""#)
        .arg(&program)
        .arg(env!("CARGO_BIN_EXE_ripht-host-smoke"))
        .arg("--worker")
        .arg("normal")
        .arg(temp.path().join("pids"));
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(5)),
        vec![worker],
        init("started program"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let started = marker_pids(&program);
    assert!(process_exists(started[0]));

    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");

    wait_until_all_reaped(&program).await;
}

#[tokio::test]
async fn configured_idle_timeout_recycles_without_polling() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let config = config_builder(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1))
        .idle_timeout(Duration::from_millis(25))
        .build()
        .expect("pool config");
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config,
        vec![command("normal", &marker)],
        init("idle recycle"),
        resolver(&temp),
    )
    .await
    .expect("runtime");

    wait_for_generation(&runtime, 2).await;
    assert!(
        runtime.snapshot().expect("host snapshot").workers()[0]
            .generation
            .get()
            >= 2
    );
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn a_worker_over_its_memory_limit_is_replaced_every_time() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let config = config_builder(1, 1, 10, Duration::from_secs(5), Duration::from_secs(5))
        .worker_memory(
            WorkerMemoryPolicy::new(NonZeroU64::MIN, Duration::from_millis(10))
                .expect("memory policy"),
        )
        .build()
        .expect("pool config");
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config,
        vec![command("normal", &marker)],
        init("memory limit"),
        resolver(&temp),
    )
    .await
    .expect("runtime");

    wait_for_workers(&runtime, "four replacements", |workers| {
        workers[0].generation.get() == 5
    })
    .await;

    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn a_roll_replaces_a_worker_that_could_not_start_again() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let refuse = temp.path().join("pids.refuse");
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(5), Duration::from_secs(5)),
        vec![command("refusable", &marker)],
        init("roll after failed starts"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    std::fs::write(&refuse, "").expect("refuse signal");
    runtime
        .dispatch("/crash".to_string(), TextAdapter::new())
        .await
        .expect_err("a crash");
    wait_for_state(&runtime, WorkerState::Retrying).await;
    std::fs::remove_file(&refuse).expect("lift the refusal");

    let outcome = runtime
        .control()
        .roll_workers(RollRequest::default())
        .await
        .expect("roll");

    assert_eq!(outcome.replaced(), 1);
    runtime
        .dispatch("/after-roll".to_string(), TextAdapter::new())
        .await
        .expect("a request after the roll");
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn the_status_shows_how_many_children_a_worker_prespawned() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config_builder(1, 1, 10, Duration::from_secs(5), Duration::from_secs(5))
            .build()
            .expect("pool config"),
        vec![command("children-ready", &marker)],
        init("prespawned children"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let prespawned = |workers: &[WorkerStatus]| workers[0].prespawned_children == 3;
    wait_for_workers(&runtime, "the report", prespawned).await;

    runtime
        .dispatch("/after-report".to_string(), TextAdapter::new())
        .await
        .expect("a request after the report");

    assert!(prespawned(&workers(&runtime)));
    stop(&runtime).await;
    assert_eq!(workers(&runtime)[0].prespawned_children, 0);
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn active_worker_rss_breach_waits_for_request_done() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let memory =
        WorkerMemoryPolicy::new(NonZeroU64::MIN, Duration::from_millis(10)).expect("memory policy");
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::new(10).expect("request budget"))
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_millis(50))
        .worker_memory(memory)
        .process_model(ProcessModel::Exec)
        .build()
        .expect("pool config");
    let runtime = Arc::new(
        HostRuntime::<TestInit, TestRequest>::start(
            config,
            vec![command("hold-request", &marker)],
            init("active memory breach"),
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let request = spawn_dispatch(&runtime, "/hold");

    wait_for_state(&runtime, WorkerState::Leased).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0].state,
        WorkerState::Leased
    );
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0]
            .generation
            .get(),
        1
    );

    std::fs::write(format!("{}.release", marker.display()), "release").expect("release signal");
    assert!(request.await.expect("request task").is_ok());
    wait_for_generation(&runtime, 2).await;
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0]
            .generation
            .get(),
        2
    );

    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn a_queued_request_whose_client_left_never_starts() {
    let temp = TempDir::new().expect("tempdir");
    let (runtime, marker) = start_holding(&temp, 1).await;
    let (held, _) = hold(&runtime, &marker).await;
    let queued = spawn_dispatch(&runtime, "/queued");
    wait_for_queue(&runtime, 1).await;

    queued.abort();
    queued.await.expect_err("an aborted client");
    wait_for_queue(&runtime, 0).await;
    release(&marker);
    held.await.expect("request task").expect("the held request");
    wait_for_state(&runtime, WorkerState::Idle).await;

    let worker = &workers(&runtime)[0];
    assert_eq!((worker.generation.get(), worker.request_count), (1, 1));
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn queued_deadline_expires_without_leasing_replacement() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
            config(1, 1, 10, Duration::from_millis(150), Duration::from_secs(1)),
            vec![command("normal", &marker)],
            init("queued deadline"),
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let active = spawn_dispatch(&runtime, "/hang");
    wait_for_state(&runtime, WorkerState::Leased).await;
    let queued = spawn_dispatch(&runtime, "/queued");
    wait_for_queue(&runtime, 1).await;

    assert!(matches!(
        queued.await.expect("queued task"),
        Err(RuntimeError::RequestTimeout)
    ));
    assert!(active.await.expect("active task").is_err());
    wait_for_generation(&runtime, 2).await;
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0]
            .generation
            .get(),
        2
    );
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn dropping_final_handle_eventually_reaps_children() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(1), Duration::from_secs(1)),
        vec![command("normal", &marker)],
        init("drop cleanup"),
        resolver(&temp),
    )
    .await
    .expect("runtime");

    assert!(!marker_pids(&marker).is_empty());
    drop(runtime);
    tokio::time::timeout(Duration::from_secs(1), async {
        while marker_pids(&marker).into_iter().any(process_exists) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("drop cleanup deadline");
}

#[tokio::test]
async fn a_pool_whose_replacements_fail_answers_again_once_one_starts() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let refuse = PathBuf::from(format!("{}.refuse", marker.display()));
    let runtime = HostRuntime::start(
        config(1, 4, 10, Duration::from_secs(30), Duration::from_secs(10)),
        vec![command("refusable", &marker)],
        init("refused replacements"),
        resolver(&temp),
    )
    .await
    .expect("runtime");

    std::fs::write(&refuse, "").expect("refuse signal");
    assert!(
        runtime
            .dispatch("/crash".to_string(), TextAdapter::new())
            .await
            .is_err()
    );
    wait_for_workers(&runtime, "three failed replacements", |_| {
        marker_pids(&marker).len() >= 4
    })
    .await;
    let refused = tokio::time::timeout(
        Duration::from_secs(10),
        runtime.dispatch("/while-down".to_string(), TextAdapter::new()),
    )
    .await
    .expect("a prompt refusal");
    assert!(
        matches!(refused, Err(RuntimeError::WorkerUnavailable)),
        "{refused:?}"
    );

    std::fs::remove_file(&refuse).expect("lift the refusal");
    wait_for_workers(&runtime, "a replacement", |workers| {
        workers[0].state == WorkerState::Idle
    })
    .await;
    assert!(
        runtime
            .dispatch("/after".to_string(), TextAdapter::new())
            .await
            .is_ok()
    );
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

async fn start_holding(
    temp: &TempDir,
    workers: u32,
) -> (Arc<HostRuntime<TestInit, TestRequest>>, PathBuf) {
    let marker = temp.path().join("pids");
    let commands = (0..workers)
        .map(|_| command("hold-request", &marker))
        .collect();
    let runtime = HostRuntime::start(
        config(
            workers,
            4,
            100,
            Duration::from_secs(10),
            Duration::from_secs(5),
        ),
        commands,
        init("roll"),
        resolver(temp),
    )
    .await
    .expect("runtime");

    (Arc::new(runtime), marker)
}

fn workers(runtime: &HostRuntime<TestInit, TestRequest>) -> Vec<WorkerStatus> {
    runtime
        .snapshot()
        .expect("host snapshot")
        .workers()
        .to_vec()
}

async fn wait_for_workers(
    runtime: &HostRuntime<TestInit, TestRequest>,
    what: &str,
    done: impl Fn(&[WorkerStatus]) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done(&workers(runtime)) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}: {:?}", workers(runtime)));
}

async fn hold(
    runtime: &Arc<HostRuntime<TestInit, TestRequest>>,
    marker: &Path,
) -> (tokio::task::JoinHandle<Result<String, RuntimeError>>, u32) {
    let request = spawn_dispatch(runtime, "/hold");
    let events = PathBuf::from(format!("{}.events", marker.display()));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !std::fs::read_to_string(&events).is_ok_and(|events| events.contains("hold_entered"))
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the held request to start");
    let held = workers(runtime)
        .into_iter()
        .find(|worker| worker.state == WorkerState::Leased)
        .expect("a leased worker");

    (request, held.slot_id)
}

/// Asks for a roll and returns once the supervisor's mailbox holds the request,
/// ahead of any later one.
async fn request_roll(
    runtime: &HostRuntime<TestInit, TestRequest>,
) -> Pin<Box<impl Future<Output = Result<RollOutcome, RollError>> + use<>>> {
    let control = runtime.control();
    let mut roll = Box::pin(async move { control.roll_workers(RollRequest::default()).await });
    tokio::select! {
        biased;
        end = &mut roll => panic!("the roll ended at once: {end:?}"),
        () = std::future::ready(()) => {}
    }

    roll
}

fn release(marker: &Path) {
    std::fs::write(format!("{}.release", marker.display()), "release").expect("release signal");
}

#[tokio::test]
async fn a_roll_replaces_a_busy_worker_after_its_request() {
    let temp = TempDir::new().expect("tempdir");
    let (runtime, marker) = start_holding(&temp, 2).await;
    let before = workers(&runtime);
    let (request, held) = hold(&runtime, &marker).await;
    let roll = {
        let control = runtime.control();
        tokio::spawn(async move { control.roll_workers(RollRequest::default()).await })
    };

    wait_for_workers(&runtime, "the idle worker's replacement", |workers| {
        workers.iter().any(|worker| {
            worker.slot_id != held
                && worker.generation.get() == 2
                && worker.state == WorkerState::Idle
        })
    })
    .await;
    let busy = workers(&runtime)[held as usize].clone();
    assert_eq!(
        (busy.generation.get(), busy.state),
        (1, WorkerState::Leased)
    );
    assert_eq!(busy.pid, before[held as usize].pid);
    assert!(!roll.is_finished(), "the roll waits for the busy worker");

    release(&marker);
    assert!(request.await.expect("request task").is_ok());
    let outcome = roll.await.expect("roll task").expect("roll");
    let after = workers(&runtime);

    assert_eq!(outcome.replaced(), 2);
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(new.generation.get(), 2, "{after:?}");
        assert_ne!(new.pid, old.pid, "{after:?}");
    }
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

/// Two releases, and the link that names the one to serve.
#[cfg(unix)]
struct Releases {
    current: PathBuf,
    entries: [PathBuf; 2],
}

#[cfg(unix)]
impl Releases {
    fn create(temp: &TempDir) -> Self {
        let releases = ["release-a", "release-b"].map(|name| {
            let release = temp.path().join(name);
            std::fs::create_dir_all(release.join("public")).expect("public root");
            std::fs::write(release.join("public/index.php"), "<?php").expect("entry");
            release.canonicalize().expect("release")
        });
        let current = temp.path().join("current");
        std::os::unix::fs::symlink(&releases[0], &current).expect("link");

        Self {
            current,
            entries: releases.map(|release| release.join("public/index.php")),
        }
    }

    fn resolver(&self) -> ServeResolver {
        ServeResolver::new(&self.current, &ResolverConfig::default()).expect("resolver")
    }

    fn link_second(&self) {
        let release = self.entries[1].ancestors().nth(2).expect("release");
        let next = self.current.with_extension("next");
        std::os::unix::fs::symlink(release, &next).expect("next link");
        std::fs::rename(&next, &self.current).expect("swap the link");
    }
}

/// The script the runtime answers `/` with.
#[cfg(unix)]
fn served_entry(runtime: &HostRuntime<TestInit, TestRequest>) -> PathBuf {
    match runtime.resolve(&ripht_host::ServeRequest::get("/")) {
        ripht_host::ServePlan::PhpScriptFile(plan) => plan.script_filename.as_path().to_owned(),
        other => panic!("not a PHP request: {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_roll_serves_the_release_its_root_link_names() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let releases = Releases::create(&temp);
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(2, 1, 10, Duration::from_secs(5), Duration::from_secs(5)),
        vec![command("normal", &marker), command("normal", &marker)],
        init("release link"),
        releases.resolver(),
    )
    .await
    .expect("runtime");

    releases.link_second();
    assert_eq!(served_entry(&runtime), releases.entries[0]);

    runtime
        .control()
        .roll_workers(RollRequest::default())
        .await
        .expect("roll");

    assert_eq!(served_entry(&runtime), releases.entries[1]);
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[cfg(unix)]
#[tokio::test]
async fn a_roll_serves_the_next_release_once_a_new_worker_is_ready() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let events = temp.path().join("pids.events");
    let releases = Releases::create(&temp);
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 1, 10, Duration::from_secs(10), Duration::from_secs(10)),
        vec![command("blocked-replacement-ready", &marker)],
        init("release once ready"),
        releases.resolver(),
    )
    .await
    .expect("runtime");

    releases.link_second();
    let rolled = request_roll(&runtime).await;
    wait_for_workers(&runtime, "the new worker to start", |_| {
        std::fs::read_to_string(&events).is_ok_and(|events| events.contains("replacement_waiting"))
    })
    .await;
    assert_eq!(served_entry(&runtime), releases.entries[0]);

    std::fs::write(temp.path().join("pids.ready"), "").expect("ready signal");
    rolled.await.expect("roll");
    assert_eq!(served_entry(&runtime), releases.entries[1]);
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_roll_leaves_the_release_until_the_next_one() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let refuse = temp.path().join("pids.refuse");
    let releases = Releases::create(&temp);
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(2, 1, 10, Duration::from_secs(5), Duration::from_secs(5)),
        vec![command("refusable", &marker), command("refusable", &marker)],
        init("failed roll"),
        releases.resolver(),
    )
    .await
    .expect("runtime");

    releases.link_second();
    std::fs::write(&refuse, "").expect("refuse starts");
    let rolled = runtime.control().roll_workers(RollRequest::default()).await;
    assert!(
        matches!(rolled, Err(RollError::ReplacementFailed { .. })),
        "{rolled:?}"
    );
    std::fs::remove_file(&refuse).expect("allow starts");
    wait_for_workers(&runtime, "a start after the failed roll", |workers| {
        workers
            .iter()
            .all(|worker| worker.state == WorkerState::Idle)
    })
    .await;
    runtime
        .dispatch("/after-failed-roll".to_string(), TextAdapter::new())
        .await
        .expect("a request after the failed roll");

    assert_eq!(served_entry(&runtime), releases.entries[0]);
    runtime
        .control()
        .roll_workers(RollRequest::default())
        .await
        .expect("roll");
    assert_eq!(served_entry(&runtime), releases.entries[1]);
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn a_roll_whose_document_root_is_broken_stops_no_worker() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(2, 1, 10, Duration::from_secs(5), Duration::from_secs(5)),
        vec![command("normal", &marker), command("normal", &marker)],
        init("broken document root"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let before = workers(&runtime);
    std::fs::remove_file(temp.path().join("public/index.php")).expect("remove the entry");

    let rolled = runtime.control().roll_workers(RollRequest::default()).await;

    assert!(
        matches!(rolled, Err(RollError::PublicRoot(_))),
        "{rolled:?}"
    );
    assert_eq!(workers(&runtime), before);
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn a_roll_requested_during_another_replaces_what_the_first_started() {
    let temp = TempDir::new().expect("tempdir");
    let markers = [temp.path().join("slot-0"), temp.path().join("slot-1")];
    std::fs::write(format!("{}.ready", markers[1].display()), "").expect("slot 1 ready signal");
    let runtime = HostRuntime::start(
        config(2, 4, 100, Duration::from_secs(10), Duration::from_secs(10)),
        markers
            .iter()
            .map(|marker| command("blocked-replacement-ready", marker))
            .collect(),
        init("overlapping rolls"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let events = format!("{}.events", markers[0].display());
    let first = request_roll(&runtime).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !std::fs::read_to_string(&events)
            .is_ok_and(|events| events.contains("replacement_waiting"))
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("slot 0's replacement to start");

    let second = request_roll(&runtime).await;
    std::fs::write(format!("{}.ready", markers[0].display()), "").expect("slot 0 ready signal");

    assert_eq!(first.await.expect("first roll").replaced(), 2);
    assert_eq!(second.await.expect("second roll").replaced(), 2);
    let generations = workers(&runtime)
        .iter()
        .map(|worker| worker.generation.get())
        .collect::<Vec<_>>();
    assert_eq!(
        generations,
        [3, 2],
        "slot 0's first replacement started before the second roll, so it was replaced again"
    );
    stop(&runtime).await;
    for marker in &markers {
        assert_all_reaped(marker);
    }
}

#[tokio::test]
async fn a_failed_replacement_ends_the_roll_and_the_other_workers_keep_serving() {
    let temp = TempDir::new().expect("tempdir");
    let markers = [temp.path().join("slot-0"), temp.path().join("slot-1")];
    let runtime = HostRuntime::start(
        config(
            2,
            4,
            100,
            Duration::from_secs(5),
            Duration::from_millis(500),
        ),
        markers
            .iter()
            .map(|marker| command("hang-replacement", marker))
            .collect(),
        init("failed roll"),
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let before = runtime
        .snapshot()
        .expect("host snapshot")
        .workers()
        .to_vec();

    let rolled = runtime.control().roll_workers(RollRequest::default()).await;

    assert!(
        matches!(
            rolled,
            Err(RollError::ReplacementFailed {
                slot: Some(0),
                source: RuntimeError::StartupTimeout,
            })
        ),
        "{rolled:?}"
    );
    let after = runtime
        .snapshot()
        .expect("host snapshot")
        .workers()
        .to_vec();
    assert_eq!(after[1], before[1], "the roll stopped no second worker");
    assert_eq!(
        runtime
            .dispatch("/after-failed-roll".to_string(), TextAdapter::new())
            .await
            .map(|_| ())
            .map_err(|error| error.to_string()),
        Ok(())
    );
    stop(&runtime).await;
    for marker in &markers {
        assert_all_reaped(marker);
    }
}

fn drain() -> ShutdownRequest {
    ShutdownRequest::graceful()
        .drain(Duration::from_secs(5))
        .deadline(Duration::from_secs(10))
        .build()
        .expect("shutdown")
}

#[tokio::test]
async fn a_drain_answers_the_requests_queued_behind_its_only_worker() {
    let temp = TempDir::new().expect("tempdir");
    let (runtime, marker) = start_holding(&temp, 1).await;
    let (held, _) = hold(&runtime, &marker).await;
    let queued = ["/first", "/second"].map(|path| spawn_dispatch(&runtime, path));
    wait_for_queue(&runtime, 2).await;

    runtime
        .control()
        .request_shutdown(drain())
        .await
        .expect("drain");
    release(&marker);

    for request in [held].into_iter().chain(queued) {
        let answer = request.await.expect("request task");
        assert!(answer.is_ok(), "{answer:?}");
    }
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn a_shutdown_is_the_reason_its_workers_end() {
    let temp = TempDir::new().expect("tempdir");
    let (runtime, marker) = start_holding(&temp, 2).await;
    let mut facts = runtime.control().subscribe_facts();
    let (held, _) = hold(&runtime, &marker).await;

    runtime
        .control()
        .request_shutdown(drain())
        .await
        .expect("drain");
    release(&marker);
    assert!(held.await.expect("request task").is_ok());
    stop(&runtime).await;

    let mut reasons = Vec::new();
    while reasons.len() < 2 {
        if let HostFact::WorkerExited { reason, .. } = facts.receive().await.expect("a fact") {
            reasons.push(reason);
        }
    }
    assert_eq!(reasons, [Some(WorkerStopReason::Shutdown); 2]);
    assert_all_reaped(&marker);
}

/// The lines logged for workers that ended: level, message, and the fields
/// that are the same in every run.
#[derive(Clone, Default)]
struct ExitLines(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> Layer<S> for ExitLines {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut line = ExitLine::default();
        event.record(&mut line);
        if line.event == "worker.exited" {
            self.0.lock().expect("exit lines").push(format!(
                "{} {}{}",
                event.metadata().level(),
                line.message,
                line.fields
            ));
        }
    }
}

#[derive(Default)]
struct ExitLine {
    event: String,
    message: String,
    fields: String,
}

impl tracing::field::Visit for ExitLine {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "slot_id" | "generation" | "pid" | "exit_code" | "signal" | "rss_bytes" => {}
            name => self.fields += &format!(" {name}={value:?}"),
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "event" => self.event = value.to_string(),
            name => self.fields += &format!(" {name}={value}"),
        }
    }
}

/// Runs `act` against one worker and returns the first `count` exit lines.
async fn exit_lines(
    count: usize,
    config: PoolConfigBuilder,
    mode: &str,
    act: impl AsyncFnOnce(&Arc<HostRuntime<TestInit, TestRequest>>, &Path),
) -> Vec<String> {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let lines = ExitLines::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(lines.clone()));
    let runtime = Arc::new(
        HostRuntime::<TestInit, TestRequest>::start(
            config.build().expect("pool config"),
            vec![command(mode, &marker)],
            init("exit lines"),
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );

    act(&runtime, &marker).await;
    let logged = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(logged) = lines.0.lock().expect("exit lines").get(..count) {
                break logged.to_vec();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("exit line");
    stop(&runtime).await;
    assert_all_reaped(&marker);

    logged
}

/// Refuses every response.
struct RefusingAdapter;

impl RuntimeAdapter<String> for RefusingAdapter {
    type Payload = TestRequest;
    type Response = ();

    fn project(&mut self, path: String) -> Result<Self::Payload, RuntimeError> {
        Ok(TestRequest { path })
    }

    fn emit(&mut self, _frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        Err(RuntimeError::ResponseProjection("refused"))
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

#[tokio::test]
async fn the_exit_line_of_a_worker_says_why_the_host_stopped_it() {
    let pool = || config_builder(1, 1, 10, Duration::from_secs(5), Duration::from_secs(5));
    let timed = config_builder(1, 1, 10, Duration::from_millis(100), Duration::from_secs(5));
    let single = config_builder(1, 1, 1, Duration::from_secs(5), Duration::from_secs(5));
    let limited = || {
        pool().worker_memory(
            WorkerMemoryPolicy::new(NonZeroU64::MIN, Duration::from_millis(10))
                .expect("memory policy"),
        )
    };
    let request = async |runtime: &Arc<HostRuntime<TestInit, TestRequest>>, path: &str| {
        runtime
            .dispatch(path.to_string(), TextAdapter::new())
            .await
            .map(drop)
    };

    let crashed = exit_lines(1, pool(), "normal", async |runtime, _| {
        request(runtime, "/crash").await.expect_err("a crash");
    });
    assert_eq!(crashed.await, ["WARN worker 0 exited"]);

    let timed_out = exit_lines(1, timed, "normal", async |runtime, _| {
        request(runtime, "/hang").await.expect_err("a timeout");
    });
    assert_eq!(
        timed_out.await,
        ["WARN worker 0 stopped reason=request_timeout"]
    );

    let refused = exit_lines(1, pool(), "normal", async |runtime, _| {
        runtime
            .dispatch("/refused".to_string(), RefusingAdapter)
            .await
            .expect_err("a refused response");
    });
    assert_eq!(
        refused.await,
        ["WARN worker 0 stopped reason=response_refused"]
    );

    let malformed = exit_lines(1, pool(), "normal", async |runtime, _| {
        request(runtime, "/malformed").await.expect_err("bad frame");
    });
    assert_eq!(
        malformed.await,
        ["WARN worker 0 stopped reason=protocol_error \
          error=worker protocol failed: response frame request_done arrived while expecting trace_selection_refused_head_or_router_declined"]
    );

    let used_up = exit_lines(1, single, "normal", async |runtime, _| {
        request(runtime, "/last").await.expect("the last request");
    });
    assert_eq!(used_up.await, ["INFO worker 0 stopped reason=max_requests"]);

    let asked = exit_lines(1, pool(), "host-request", async |runtime, _| {
        request(runtime, "/host-request/recycle")
            .await
            .expect("a request that asks for a new worker");
    });
    assert_eq!(
        asked.await,
        ["INFO worker 0 stopped reason=requested_by_php"]
    );

    let idle = pool().idle_timeout(Duration::from_millis(25));
    let idle = exit_lines(1, idle, "normal", async |_, _| {});
    assert_eq!(idle.await, ["INFO worker 0 stopped reason=idle_timeout"]);

    let large = exit_lines(1, limited(), "hold-request", async |runtime, marker| {
        let (held, _) = hold(runtime, marker).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        release(marker);
        held.await.expect("request task").expect("the held request");
    });
    assert_eq!(
        large.await,
        ["WARN worker 0 stopped reason=memory_limit rss_limit_bytes=1"]
    );

    let unused = exit_lines(2, limited(), "normal", async |_, _| {});
    assert_eq!(
        unused.await,
        [
            "WARN worker 0 stopped reason=memory_limit rss_limit_bytes=1",
            "WARN worker 0 stopped reason=memory_limit rss_limit_bytes=1 retry_in_ms=100",
        ]
    );

    let rolled = exit_lines(1, pool(), "normal", async |runtime, _| {
        runtime
            .control()
            .roll_workers(RollRequest::default())
            .await
            .expect("roll");
    });
    assert_eq!(rolled.await, ["INFO worker 0 stopped reason=roll"]);

    let drained = exit_lines(1, pool(), "normal", async |runtime, _| {
        runtime.shutdown(drain()).await.expect("shutdown");
    });
    assert_eq!(drained.await, ["INFO worker 0 stopped reason=shutdown"]);

    let canceled = exit_lines(1, pool(), "normal", async |runtime, _| {
        let held = spawn_dispatch(runtime, "/hang");
        wait_for_state(runtime, WorkerState::Leased).await;
        stop(runtime).await;
        held.await.expect("request task").expect_err("canceled");
    });
    assert_eq!(canceled.await, ["INFO worker 0 stopped reason=shutdown"]);
}

#[tokio::test]
async fn a_drain_replaces_a_crashed_worker_while_requests_are_queued() {
    let temp = TempDir::new().expect("tempdir");
    let (runtime, marker) = start_holding(&temp, 1).await;
    let (held, _) = hold(&runtime, &marker).await;
    let crash = spawn_dispatch(&runtime, "/crash");
    wait_for_queue(&runtime, 1).await;
    let queued = spawn_dispatch(&runtime, "/after-crash");
    wait_for_queue(&runtime, 2).await;

    runtime
        .control()
        .request_shutdown(drain())
        .await
        .expect("drain");
    release(&marker);

    assert!(held.await.expect("request task").is_ok());
    assert!(crash.await.expect("request task").is_err());
    let answer = queued.await.expect("request task");
    assert!(answer.is_ok(), "{answer:?}");
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn a_shutdown_cancels_a_start_in_progress() {
    for request in [drain(), ShutdownRequest::forced(None)] {
        let temp = TempDir::new().expect("tempdir");
        let marker = temp.path().join("pids");
        let runtime = HostRuntime::start(
            config(1, 1, 10, Duration::from_secs(30), Duration::from_secs(30)),
            vec![command("hang-replacement", &marker)],
            init("canceled start"),
            resolver(&temp),
        )
        .await
        .expect("runtime");
        assert!(
            runtime
                .dispatch("/crash".to_string(), TextAdapter::new())
                .await
                .is_err()
        );
        wait_for_workers(&runtime, "the replacement to start", |_| {
            marker_pids(&marker).len() == 2
        })
        .await;

        let outcome = tokio::time::timeout(Duration::from_secs(5), runtime.shutdown(request))
            .await
            .expect("a shutdown that ends before the start limit")
            .expect("shutdown");

        assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
        assert_all_reaped(&marker);
    }
}

#[tokio::test]
async fn a_drain_ends_a_roll_and_refuses_the_next() {
    let temp = TempDir::new().expect("tempdir");
    let (runtime, marker) = start_holding(&temp, 1).await;
    let (request, _) = hold(&runtime, &marker).await;
    let roll = request_roll(&runtime).await;

    runtime
        .control()
        .request_shutdown(drain())
        .await
        .expect("drain");

    assert!(matches!(roll.await, Err(RollError::NotRunning)));
    assert!(matches!(
        runtime.control().roll_workers(RollRequest::default()).await,
        Err(RollError::NotRunning)
    ));
    release(&marker);
    assert!(request.await.expect("request task").is_ok());
    stop(&runtime).await;
    assert_all_reaped(&marker);
}

#[test]
fn worker_command_requires_absolute_program() {
    assert!(matches!(
        WorkerCommand::new(PathBuf::from("php")),
        Err(RuntimeError::ProgramMustBeAbsolute)
    ));
}

fn spawn_dispatch(
    runtime: &Arc<HostRuntime<TestInit, TestRequest>>,
    path: &str,
) -> tokio::task::JoinHandle<Result<String, RuntimeError>> {
    let runtime = Arc::clone(runtime);
    let path = path.to_string();

    tokio::spawn(async move { runtime.dispatch(path, TextAdapter::new()).await })
}

async fn wait_for_state(runtime: &HostRuntime<TestInit, TestRequest>, state: WorkerState) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if runtime.snapshot().expect("host snapshot").workers()[0].state == state {
                break;
            }

            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker state deadline");
}

async fn wait_for_all_leased(runtime: &HostRuntime<TestInit, TestRequest>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if runtime
                .snapshot()
                .expect("host snapshot")
                .workers()
                .iter()
                .all(|worker| worker.state == WorkerState::Leased)
            {
                break;
            }

            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all workers leased deadline");
}

async fn wait_for_queue(runtime: &HostRuntime<TestInit, TestRequest>, queued: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if runtime.snapshot().expect("host snapshot").queued() == queued {
                break;
            }

            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queue deadline");
}

async fn wait_for_generation(runtime: &HostRuntime<TestInit, TestRequest>, generation: u64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = runtime.snapshot().expect("host snapshot");
            let worker = &snapshot.workers()[0];
            if worker.generation.get() >= generation {
                break;
            }

            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("generation deadline");
}

fn assert_all_reaped(marker: &Path) {
    for pid in marker_pids(marker) {
        assert!(!process_exists(pid), "worker {pid} remains alive");
    }
}

async fn wait_until_all_reaped(marker: &Path) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let pids = marker_pids(marker);
            if pids.into_iter().all(|pid| !process_exists(pid)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("worker reap deadline");
    assert_all_reaped(marker);
}

fn marker_pids(marker: &Path) -> Vec<u32> {
    std::fs::read_to_string(marker)
        .unwrap_or_default()
        .lines()
        .map(|line| line.parse().expect("PID"))
        .collect()
}

fn process_exists(pid: u32) -> bool {
    let pid = SystemPid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).is_some()
}
