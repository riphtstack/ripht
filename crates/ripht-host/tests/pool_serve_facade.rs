use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::body::Bytes;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use ripht_host::{
    DynamicRequest, FrameBytes, HostCall, HostCalls, HostFact, HostRouterConfig, MAX_BODY_BYTES,
    MountPrefix, PhpResponseEvent, PoolConfig, ProcessModel, ResolverConfig, RouteMount,
    RouteMountError, RuntimeAdapter, RuntimeError, ServeError, ServeResolver, ServerBuilder,
    ShutdownPhase, ShutdownRequest, TracePatterns, WorkerCommand, WorkerCount, WorkerState,
};
use ripht_php_worker::HostDecision;
use serde::Serialize;
use sysinfo::{Pid as SystemPid, ProcessesToUpdate, System};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

#[path = "support/smoke_worker.rs"]
mod smoke_worker;

use smoke_worker::smoke_worker;

/// How long a pool waits for a worker that hangs. No passing test waits for it.
const HANG: Duration = Duration::from_secs(30);

/// No passing test reaches it, and what it rules out takes [`HANG`] or more.
const LIMIT: Duration = Duration::from_secs(10);

#[derive(Clone, Serialize)]
struct TestInit {
    application: String,
}

#[derive(Serialize)]
struct TestRequest {
    path: String,
}

impl FrameBytes for TestRequest {}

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

/// Reports whether a listener accepts at `address`. An open loopback listener
/// accepts at once, so an attempt still pending after 250 ms counts as closed:
/// Windows reports a refusal only after about 2 s of retries.
async fn accepts_connections(address: std::net::SocketAddr) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_millis(250),
            tokio::net::TcpStream::connect(address)
        )
        .await,
        Ok(Ok(_))
    )
}

fn command(marker: &Path) -> WorkerCommand {
    smoke_worker("normal", marker)
}

fn host_request_command(marker: &Path) -> WorkerCommand {
    smoke_worker("host-request", marker)
}

fn host_call_command(marker: &Path) -> WorkerCommand {
    smoke_worker("host-call", marker)
}

/// Two workers, so one request can flood while another is served, and a request
/// timeout short enough to end the flood inside a test.
fn flood_config() -> PoolConfig {
    PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::new(2).expect("two workers")))
        .queue(NonZeroU32::new(2).expect("queue"))
        .max_requests(NonZeroU32::new(10).expect("request limit"))
        .request_timeout(Duration::from_secs(3))
        .startup_timeout(HANG)
        .shutdown_grace(Duration::from_millis(50))
        .process_model(ProcessModel::Exec)
        .build()
        .expect("pool config")
}

fn config() -> PoolConfig {
    config_with_grace(Duration::from_millis(50))
}

fn config_with_grace(grace: Duration) -> PoolConfig {
    PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::new(10).expect("request limit"))
        .request_timeout(HANG)
        .startup_timeout(HANG)
        .shutdown_grace(grace)
        .process_model(ProcessModel::Exec)
        .build()
        .expect("pool config")
}

fn resolver(temp: &TempDir) -> ServeResolver {
    let public = temp.path().join("public");
    std::fs::create_dir_all(&public).expect("public root");
    std::fs::write(public.join("index.php"), "<?php").expect("entry");

    ServeResolver::new(temp.path(), &ResolverConfig::default()).expect("resolver")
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
async fn an_unusable_write_timeout_is_refused_before_binding_or_starting_workers() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("occupied listener");

    for timeout in [Duration::ZERO, Duration::MAX] {
        let result = ServerBuilder::new(
            occupied.local_addr().expect("occupied address"),
            config(),
            vec![command(&marker)],
            init(),
            resolver(&temp),
            || TestAdapter,
            router(),
        )
        .write_timeout(timeout)
        .start()
        .await;

        assert!(
            matches!(result, Err(ServeError::WriteTimeout(refused)) if refused == timeout),
            "{timeout:?}"
        );
    }
    assert!(marker_pids(&marker).is_empty());
}

#[tokio::test]
async fn an_unusable_body_limit_is_refused_before_binding_or_starting_workers() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("occupied listener");
    let too_large = MAX_BODY_BYTES.checked_add(1).expect("a larger body");
    let address = occupied.local_addr().expect("occupied address");

    for (router, refusal) in [
        (
            router().request_body_timeout(Duration::ZERO),
            "request body timeout must be greater than zero",
        ),
        (
            router().request_body_limit(too_large),
            "request body limit must be 128M or less, not 134217729",
        ),
        (
            router().response_buffer_limit(too_large),
            "response buffer limit must be 128M or less, not 134217729",
        ),
    ] {
        let builder = || {
            ServerBuilder::unbound(
                config(),
                vec![command(&marker)],
                init(),
                resolver(&temp),
                || TestAdapter,
                router.clone(),
            )
        };

        let server = builder().bind(address).start().await.err();
        assert_eq!(server.expect(refusal).to_string(), refusal);

        let pool = builder().start_pool().await.err();
        assert_eq!(pool.expect(refusal).to_string(), refusal);
    }
    assert!(marker_pids(&marker).is_empty());
}

#[tokio::test]
async fn router_transform_panics_before_binding_or_starting_workers() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("occupied listener");
    let result = ServerBuilder::new(
        occupied.local_addr().expect("occupied address"),
        config(),
        vec![command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .router_transform(|router| router.merge(Router::new().fallback(|| async { "other" })))
    .start()
    .await;
    assert!(
        matches!(result, Err(ServeError::RouterTransform { ref message })
        if message.contains("fallback"))
    );
    assert!(marker_pids(&marker).is_empty());
}

#[tokio::test]
async fn canceled_startup_reaps_ready_and_booting_workers_before_returning() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let held = smoke_worker("hang-ready", &marker);
    let (cancel, canceled) = tokio::sync::watch::channel(false);
    let startup = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        flood_config(),
        vec![command(&marker), held],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .start_with_cancellation(canceled);
    let interrupt = async {
        tokio::time::timeout(LIMIT, async {
            while marker_pids(&marker).len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("both worker processes started");
        cancel.send_replace(true);
    };
    let (result, ()) = tokio::join!(startup, interrupt);

    assert!(matches!(
        result,
        Err(ServeError::Runtime(RuntimeError::StartupInterrupted))
    ));
    assert_eq!(marker_pids(&marker).len(), 2);
    assert_all_reaped(&marker);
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
    .trace_patterns(TracePatterns::default())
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
            LIMIT,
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
    tokio::time::timeout(LIMIT, async {
        loop {
            if !accepts_connections(address).await {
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

/// PHP asks the host to drain twice inside one request. The first starts the
/// graceful shutdown, the second receives the first outcome, the
/// request itself finishes, and then the listener is gone and every worker is
/// reaped.
#[tokio::test]
async fn a_php_drain_request_stops_the_listener_and_reaps_the_workers() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        // A drain from PHP waits this long for the request that asked for it.
        config_with_grace(HANG),
        vec![host_request_command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .start()
    .await
    .expect("running server");
    let address = server.local_address();
    let control = server.control();

    let (status, body) = http_get(address, "/host-request/drain-twice").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Vec<HostDecision>>(&body).expect("decisions"),
        [HostDecision::Accepted, HostDecision::Accepted],
        "the repeat returns the first outcome"
    );

    tokio::time::timeout(LIMIT, async {
        loop {
            if !accepts_connections(address).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("listener stop deadline");

    let outcome = tokio::time::timeout(LIMIT, server.wait())
        .await
        .expect("server shutdown deadline")
        .expect("server shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_eq!(
        control.snapshot().expect("terminal snapshot").phase(),
        ShutdownPhase::Stopped
    );
    assert_all_reaped(&marker);
}

/// A pool with a zero shutdown grace turns a drain from PHP into an immediate
/// cancel: the request that asked does not finish, the host stops long before
/// the request timeout, and every worker is reaped.
#[tokio::test]
async fn a_php_drain_with_zero_grace_cancels_at_once_and_reaps_the_workers() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        config_with_grace(Duration::ZERO),
        vec![host_request_command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .start()
    .await
    .expect("running server");
    let address = server.local_address();
    let asking = tokio::spawn(http_get_raw(address, "/host-request/drain"));

    let outcome = tokio::time::timeout(LIMIT, server.wait())
        .await
        .expect("server shutdown deadline")
        .expect("server shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);

    let response = asking.await.expect("client task");

    assert!(
        response.starts_with("HTTP/1.1 503 "),
        "the request that asked to drain was canceled with the rest: {response}"
    );
    assert_all_reaped(&marker);
}

/// A worker that writes host requests without ever reading a reply fills both
/// pipes and blocks. The request ends at its own deadline, no later; the other
/// worker keeps serving and the host keeps reporting while the flood runs.
#[tokio::test]
async fn a_worker_flooding_host_requests_is_bounded_by_the_request_deadline() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        flood_config(),
        vec![host_request_command(&marker), host_request_command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .start()
    .await
    .expect("running server");
    let address = server.local_address();
    let control = server.control();
    let flooded = tokio::spawn(http_get_raw(address, "/host-request/flood"));

    tokio::time::timeout(LIMIT, async {
        loop {
            let snapshot = control.snapshot().expect("snapshot while flooding");

            if snapshot
                .workers()
                .iter()
                .any(|worker| worker.state == WorkerState::Leased)
            {
                break;
            }

            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the flooding request leases a worker");

    let (status, body) = http_get(address, "/host-request/status").await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        matches!(
            serde_json::from_str::<Vec<HostDecision>>(&body).as_deref(),
            Ok([HostDecision::Status(_)])
        ),
        "the other worker responded to its own host request: {body}"
    );
    assert!(
        !flooded.is_finished(),
        "the other request finished while the flood was still running"
    );
    assert_eq!(
        control.snapshot().expect("snapshot while flooding").phase(),
        ShutdownPhase::Running
    );

    let response = flooded.await.expect("client task");

    assert!(
        response.starts_with("HTTP/1.1 504 "),
        "the flood ended at the request deadline: {response}"
    );

    let (status, _) = http_get(address, "/host-request/status").await;

    assert_eq!(status, StatusCode::OK, "the pool serves after the flood");

    control
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown request");
    server.wait().await.expect("server shutdown");
    assert_all_reaped(&marker);
}

/// Sets its flag when the handler's future is dropped, finished or not.
struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// One worker serves three host calls in turn. The first handler responds while
/// the host's read of the worker's next frame is half done, and the read
/// finishes intact. The second call's client leaves mid-call: the worker learns
/// it from the host, stops waiting, and its next frame makes the host drop the
/// handler. The third call still runs on the same worker.
#[tokio::test]
async fn a_host_call_survives_a_split_read_and_a_client_close_on_one_worker() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let held = Arc::clone(&dropped);
    let mut calls = HostCalls::default();

    calls
        .register("after-split", |_| async {
            tokio::time::sleep(Duration::from_millis(200)).await;

            Ok(Bytes::from_static(b"after split"))
        })
        .expect("a callable name");
    calls
        .register("hold", move |_| {
            let flag = DropFlag(Arc::clone(&held));

            async move {
                let _flag = flag;

                tokio::time::sleep(Duration::from_secs(3_600)).await;

                Ok(Bytes::new())
            }
        })
        .expect("a callable name");
    calls
        .register("echo", |call: HostCall| async move {
            Ok(call
                .payload()
                .iter()
                .rev()
                .copied()
                .collect::<Vec<u8>>()
                .into())
        })
        .expect("a callable name");

    let server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        config(),
        vec![host_call_command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .host_calls(calls)
    .start()
    .await
    .expect("running server");
    let address = server.local_address();
    let control = server.control();

    let (status, body) = http_get(address, "/host-call/split").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Vec<u8>>(&body).expect("split result"),
        b"after split"
    );

    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("client connection");

    stream
        .write_all(b"GET /host-call/until-closed HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request write");

    let mut opened = Vec::new();

    tokio::time::timeout(LIMIT, async {
        let mut chunk = [0_u8; 512];

        while !opened.windows(10).any(|window| window == b"data: open") {
            let read = stream.read(&mut chunk).await.expect("event read");

            assert_ne!(read, 0, "the stream ended before its first event");
            opened.extend_from_slice(&chunk[..read]);
        }
    })
    .await
    .expect("first event deadline");
    drop(stream);

    tokio::time::timeout(LIMIT, async {
        while !dropped.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the handler is dropped once the client leaves");

    let (status, body) = http_get(address, "/host-call/echo").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Vec<u8>>(&body).expect("echo result"),
        (0..=u8::MAX).rev().collect::<Vec<_>>()
    );
    assert_eq!(
        marker_pids(&marker).len(),
        1,
        "the same worker served every call"
    );

    control
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown request");
    server.wait().await.expect("server shutdown");
    assert_all_reaped(&marker);
}

/// Frames that do not show PHP left its wait are queued while a handler runs,
/// and a request may carry only two of them. A third ends the request as a
/// protocol error instead of growing the queue.
#[tokio::test]
async fn a_third_trace_during_a_host_call_ends_the_request() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let mut calls = HostCalls::default();

    calls
        .register("hold", |_| async {
            tokio::time::sleep(Duration::from_secs(3_600)).await;

            Ok(Bytes::new())
        })
        .expect("a callable name");

    let server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        config(),
        vec![host_call_command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .host_calls(calls)
    .start()
    .await
    .expect("running server");
    let control = server.control();
    let response = http_get_raw(server.local_address(), "/host-call/traces").await;

    assert!(
        response.starts_with("HTTP/1.1 502 "),
        "the request ended as a protocol failure: {response}"
    );

    control
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown request");
    server.wait().await.expect("server shutdown");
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
    tokio::time::timeout(LIMIT, request_started.notified())
        .await
        .expect("request start deadline");

    control
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown request");
    let outcome = tokio::time::timeout(LIMIT, server.wait())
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
        assert!(!accepts_connections(address).await);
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

fn mount(prefix: &str, body: &'static str) -> RouteMount {
    RouteMount::new(
        MountPrefix::new(prefix).expect("mount prefix"),
        Router::new().route("/x", get(move || async move { body })),
    )
}

/// Starts a server that must refuse `mounts`, on an address that is already
/// bound, with a worker command that records its PID if it ever runs.
///
/// A bind attempt would fail with `ServeError::Bind` and a spawned worker would
/// leave a PID in the marker, so a `RouteMount` error with an empty marker
/// proves validation ran before both.
async fn refused(mounts: Vec<RouteMount>, router: HostRouterConfig) -> RouteMountError {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("occupied listener");
    let mut builder = ServerBuilder::new(
        occupied.local_addr().expect("occupied address"),
        config(),
        vec![command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router,
    );

    for mount in mounts {
        builder = builder.mount(mount);
    }

    let error = match builder.start().await {
        Err(ServeError::RouteMount(error)) => error,
        Err(other) => panic!("expected a route mount refusal, got {other}"),
        Ok(_) => panic!("mounts must be refused"),
    };

    assert!(!marker.exists(), "a worker started before the refusal");
    assert!(marker_pids(&marker).is_empty());

    error
}

#[tokio::test]
async fn overlapping_mounts_are_refused_before_bind_and_worker_spawn() {
    let error = refused(
        vec![
            mount("/api", "a"),
            mount("/other", "b"),
            mount("/api/v1", "c"),
        ],
        router(),
    )
    .await;

    match error {
        RouteMountError::Overlap { first, second, .. } => {
            assert_eq!(first.as_str(), "/api");
            assert_eq!(second.as_str(), "/api/v1");
        }
        other => panic!("expected an overlap refusal, got {other}"),
    }
}

#[tokio::test]
async fn a_mount_on_the_status_path_is_refused_before_bind_and_worker_spawn() {
    let router = router()
        .with_status_path("/_ripht/status")
        .expect("status path");

    let error = refused(vec![mount("/_ripht", "a")], router).await;

    match error {
        RouteMountError::StatusPath {
            prefix,
            status_path,
            ..
        } => {
            assert_eq!(prefix.as_str(), "/_ripht");
            assert_eq!(status_path, "/_ripht/status");
        }
        other => panic!("expected a status path refusal, got {other}"),
    }
}

#[tokio::test]
async fn a_router_axum_cannot_nest_is_refused_with_the_panic_text() {
    let legacy = Router::new()
        .without_v07_checks()
        .route("/:id", get(|| async { "x" }));
    let mounts = vec![
        mount("/fine", "a"),
        RouteMount::new(MountPrefix::new("/legacy").expect("prefix"), legacy),
    ];

    let error = refused(mounts, router()).await;

    match error {
        RouteMountError::Nesting {
            prefix, message, ..
        } => {
            assert_eq!(prefix.as_str(), "/legacy");
            assert!(message.contains("must not start with `:`"), "{message}");
        }
        other => panic!("expected a nesting refusal, got {other}"),
    }
}

#[tokio::test]
async fn mounted_routes_are_served_and_visible_to_the_router_transform() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let observed = Arc::new(std::sync::Mutex::new(None));
    let observed_in_transform = Arc::clone(&observed);
    let server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        config(),
        vec![command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router().with_status_path("/status").expect("status path"),
    )
    .router_transform(move |router| {
        *observed_in_transform.lock().expect("observed router") = Some(router.clone());

        router.layer(axum::middleware::from_fn(
            |request, next: axum::middleware::Next| async move {
                let mut response = next.run(request).await;
                response
                    .headers_mut()
                    .insert("x-transformed", "true".parse().unwrap());
                response
            },
        ))
    })
    .mount(mount("/alpha", "from alpha"))
    .mount(mount("/beta", "from beta"))
    .start()
    .await
    .expect("running server");
    let address = server.local_address();

    assert_eq!(
        http_get(address, "/alpha/x").await,
        (StatusCode::OK, "from alpha".to_string())
    );
    assert_eq!(
        http_get(address, "/beta/x").await,
        (StatusCode::OK, "from beta".to_string())
    );

    let transformed = observed
        .lock()
        .expect("observed router")
        .take()
        .expect("the transform ran");
    for (method, expected) in [
        ("GET", StatusCode::OK),
        ("HEAD", StatusCode::OK),
        ("POST", StatusCode::METHOD_NOT_ALLOWED),
    ] {
        let response = transformed
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let response = transformed
        .oneshot(
            Request::builder()
                .uri("/alpha/x")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router response");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");

    assert_eq!(body.as_ref(), b"from alpha");

    let mut php = tokio::net::TcpStream::connect(address).await.unwrap();
    php.write_all(b"GET /application HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    php.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("x-transformed: true"), "{response}");

    let outcome = server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_all_reaped(&marker);
}

/// The body is taken off the connection, which is ready for the next request.
#[tokio::test]
async fn the_status_path_of_a_transformed_router_refuses_an_upload() {
    let temp = TempDir::new().expect("tempdir");
    let server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        config(),
        vec![command(&temp.path().join("pids"))],
        init(),
        resolver(&temp),
        || TestAdapter,
        router().with_status_path("/status").expect("status path"),
    )
    .router_transform(|router| router)
    .start()
    .await
    .expect("running server");
    let mut facts = server.control().subscribe_facts();
    let mut client = tokio::net::TcpStream::connect(server.local_address())
        .await
        .expect("client connection");
    let body = vec![b'x'; 4 * 1024 * 1024];
    let head = format!(
        "POST /status HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );

    client.write_all(head.as_bytes()).await.expect("request");
    client.write_all(&body).await.expect("the whole upload");
    client
        .write_all(b"GET /next HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("the next request");
    let mut responses = String::new();
    tokio::time::timeout(LIMIT, client.read_to_string(&mut responses))
        .await
        .expect("response deadline")
        .expect("responses");

    assert!(
        responses.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
        "{responses}"
    );
    assert!(
        responses.contains("\r\nallow: GET, HEAD\r\n"),
        "{responses}"
    );
    assert!(responses.ends_with(":/next"), "{responses}");

    server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown");
    let refusals = std::iter::from_fn(|| facts.try_receive().ok())
        .filter(|fact| {
            matches!(
                fact,
                HostFact::RequestCompleted(request)
                    if request.path == "/status" && request.status_code == 405
            )
        })
        .count();
    assert_eq!(refusals, 1);
}

/// A mounted router that carries its own `.fallback` is nested beside the
/// host's PHP fallback, and each responds only to its own paths.
///
/// The smoke worker responds to a PHP request with `generation-<n>:<path>`, so a
/// body in that shape proves the request reached the worker and not a mount.
#[tokio::test]
async fn a_mount_with_its_own_fallback_and_the_php_application_respond_to_their_own_paths() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let mounted = Router::new()
        .route("/x", get(|| async { "mount route" }))
        .fallback(|| async { "mount fallback" });
    let server = ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        config(),
        vec![command(&marker)],
        init(),
        resolver(&temp),
        || TestAdapter,
        router(),
    )
    .mount(RouteMount::new(
        MountPrefix::new("/mounted").expect("mount prefix"),
        mounted,
    ))
    .start()
    .await
    .expect("running server");
    let address = server.local_address();

    assert_eq!(
        http_get(address, "/mounted/x").await,
        (StatusCode::OK, "mount route".to_string())
    );
    assert_eq!(
        http_get(address, "/mounted/anything/else").await,
        (StatusCode::OK, "mount fallback".to_string())
    );

    let (status, body) = http_get(address, "/application").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.ends_with(":/application"), "{body}");
    assert!(body.starts_with("generation-"), "{body}");

    let (status, body) = http_get(address, "/mountedx").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.ends_with(":/mountedx"), "{body}");
    assert!(body.starts_with("generation-"), "{body}");

    let outcome = server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_all_reaped(&marker);
}

/// `router_transform` keeps one transformation, so the second call replaces the
/// first and only the second runs.
#[tokio::test]
async fn a_second_router_transform_replaces_the_first() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let first_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let second_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let first = Arc::clone(&first_ran);
    let second = Arc::clone(&second_ran);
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
        first.store(true, std::sync::atomic::Ordering::SeqCst);

        router
    })
    .router_transform(move |router| {
        second.store(true, std::sync::atomic::Ordering::SeqCst);

        router
    })
    .start()
    .await
    .expect("running server");

    assert!(!first_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert!(second_ran.load(std::sync::atomic::Ordering::SeqCst));

    let outcome = server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_all_reaped(&marker);
}

async fn http_get(address: std::net::SocketAddr, path: &str) -> (StatusCode, String) {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("client connection");

    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("request write");

    let mut response = Vec::new();

    tokio::time::timeout(LIMIT, stream.read_to_end(&mut response))
        .await
        .expect("response deadline")
        .expect("response read");

    let response = String::from_utf8(response).expect("utf-8 response");
    let (head, body) = response.split_once("\r\n\r\n").expect("response head");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .and_then(|code| StatusCode::from_u16(code).ok())
        .expect("status line");

    (status, body.to_string())
}

/// Reads whatever the host sends for one request, however the connection ends.
async fn http_get_raw(address: std::net::SocketAddr, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("client connection");

    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("request write");

    let mut response = Vec::new();
    let read = tokio::time::timeout(LIMIT, stream.read_to_end(&mut response))
        .await
        .expect("response deadline");

    // A connection the host resets ends the read with an error; what arrived
    // before it is still the response.
    let _ = read;

    String::from_utf8_lossy(&response).into_owned()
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
    tokio::time::timeout(LIMIT, async {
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
