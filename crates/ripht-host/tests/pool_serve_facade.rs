use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ripht_host::{
    DynamicRequest, HostFact, HostRouterConfig, PhpResponseEvent, PoolConfig, ResolverConfig,
    RestartPolicy, RuntimeAdapter, RuntimeError, ServeError, ServeMode, ServeResolver,
    ServerBuilder, ShutdownPhase, ShutdownRequest, TraceSelection, WorkerCommand, WorkerCount,
};
use serde::Serialize;
use sysinfo::{Pid as SystemPid, ProcessesToUpdate, System};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;

#[derive(Clone, Serialize)]
struct TestInit {
    application: String,
}

#[derive(Serialize)]
struct TestRequest {
    path: String,
}

struct TestAdapter;

impl RuntimeAdapter<DynamicRequest> for TestAdapter {
    type Payload = TestRequest;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        Ok(TestRequest { path: request.path })
    }

    fn emit(&mut self, _event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

fn command(marker: &Path) -> WorkerCommand {
    WorkerCommand::new(PathBuf::from(env!("CARGO_BIN_EXE_ripht-host-smoke")))
        .expect("absolute smoke command")
        .arg("--worker")
        .arg("normal")
        .arg(marker.to_string_lossy())
}

fn config() -> PoolConfig {
    PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::new(10).expect("request limit"))
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(1))
        .shutdown_grace(Duration::from_millis(50))
        .restart(RestartPolicy::OnCrash)
        .build()
        .expect("pool config")
}

fn resolver(temp: &TempDir) -> ServeResolver {
    let public = temp.path().join("public");
    std::fs::create_dir_all(&public).expect("public root");
    std::fs::write(public.join("index.php"), "<?php").expect("entry");
    let config = ResolverConfig {
        mode: ServeMode::FrontController,
        ..ResolverConfig::default()
    };

    ServeResolver::new(temp.path(), &config).expect("resolver")
}

fn init() -> TestInit {
    TestInit {
        application: "facade test".to_string(),
    }
}

fn router() -> HostRouterConfig {
    HostRouterConfig::new(NonZeroUsize::new(1024).expect("body limit"))
}

#[tokio::test]
async fn binding_failure_does_not_start_workers() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("occupied listener");
    let address = occupied.local_addr().expect("occupied address");

    let result = ServerBuilder::new(
        address,
        config(),
        vec![command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .start()
    .await;

    assert!(matches!(result, Err(ServeError::Bind { .. })));
    assert!(marker_pids(&marker).is_empty());
}

#[tokio::test]
async fn control_stops_listener_and_reaps_workers() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let transformed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transformed_in_router = Arc::clone(&transformed);
    let mut server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        config(),
        vec![command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .trace_selection(TraceSelection::default())
    .router_transform(move |router| {
        transformed_in_router.store(true, std::sync::atomic::Ordering::SeqCst);
        router
    })
    .start()
    .await
    .expect("running server");
    let address = server.local_address();
    let control = server.control();

    assert!(transformed.load(std::sync::atomic::Ordering::SeqCst));
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(1),
            server
                .take_startup_facts()
                .expect("startup facts")
                .receive()
        )
        .await,
        Ok(Ok(HostFact::WorkerChanged(_)))
    ));

    control
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown request");
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if tokio::net::TcpStream::connect(address).await.is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("listener stop deadline");

    let outcome = server.wait().await.expect("shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_all_reaped(&marker);
}

#[tokio::test]
async fn stopped_host_aborts_a_stalled_http_connection() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let request_started = Arc::new(tokio::sync::Notify::new());
    let route_started = Arc::clone(&request_started);
    let server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        config(),
        vec![command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .router_transform(move |router| {
        router.route(
            "/stall",
            axum::routing::get(move || {
                let route_started = Arc::clone(&route_started);
                async move {
                    route_started.notify_one();
                    std::future::pending::<String>().await
                }
            }),
        )
    })
    .start()
    .await
    .expect("running server");
    let address = server.local_address();
    let control = server.control();
    let mut client = tokio::net::TcpStream::connect(address)
        .await
        .expect("client connection");
    client
        .write_all(b"GET /stall HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request write");
    tokio::time::timeout(Duration::from_secs(1), request_started.notified())
        .await
        .expect("request start deadline");

    control
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown request");
    let outcome = tokio::time::timeout(Duration::from_secs(1), server.wait())
        .await
        .expect("server shutdown deadline")
        .expect("server shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_all_reaped(&marker);
}

#[test]
fn dropping_server_outside_runtime_context_reaps_workers() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let server = runtime
        .block_on(
            ServerBuilder::new(
                "127.0.0.1:0".parse().expect("listener address"),
                config(),
                vec![command(&marker)],
                init(),
                resolver(&temp),
                || TestAdapter,
                router(),
            )
            .start(),
        )
        .expect("running server");
    let address = server.local_address();
    let retained_control = server.control();

    drop(server);
    runtime.block_on(async {
        wait_until_all_reaped(&marker).await;
        assert!(tokio::net::TcpStream::connect(address).await.is_err());
        assert_eq!(
            retained_control
                .wait_stopped()
                .await
                .expect("retained control observes exact cleanup")
                .snapshot
                .phase,
            ShutdownPhase::Stopped
        );
    });
}

fn marker_pids(marker: &Path) -> Vec<u32> {
    std::fs::read_to_string(marker)
        .unwrap_or_default()
        .lines()
        .map(|line| line.parse().expect("PID"))
        .collect()
}

fn assert_all_reaped(marker: &Path) {
    for pid in marker_pids(marker) {
        assert!(!process_exists(pid), "worker {pid} remains alive");
    }
}

async fn wait_until_all_reaped(marker: &Path) {
    tokio::time::timeout(Duration::from_secs(2), async {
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

fn process_exists(pid: u32) -> bool {
    let pid = SystemPid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).is_some()
}
