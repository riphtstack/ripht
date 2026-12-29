#![cfg(unix)]

use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use ripht_host::{
    DynamicRequest, ForwardedHeader, FrameBytes, HostFact, HostRouterConfig, HostRuntime,
    PhpRequestPayload, PhpResponseEvent, PoolConfig, ProcessModel, ProxyNetwork, RequestCompletion,
    RequestTrace, ResolverConfig, RuntimeAdapter, RuntimeError, ServeResolver, ServerBuilder,
    ShutdownRequest, TracePatterns, TrustedProxies, WorkerCommand, WorkerCount, host_router,
    project_request, serve_router,
};
use ripht_php_worker::{
    HostDecision, HostPhase, HostStatusFacts, HostWorkerCounts, PhpRequestFrame, ProtocolError,
    TRACE_CONFIGURATION_FRAME_LIMIT,
};
use serde::Serialize;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;

#[derive(Clone, Serialize)]
struct TestInit {
    application: &'static str,
}

#[derive(Serialize)]
struct TestPayload {
    path: String,
}

impl FrameBytes for TestPayload {}

#[derive(Clone, Default)]
struct AccessCapture(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

type AccessEvents = Arc<Mutex<Vec<BTreeMap<String, String>>>>;
type FactEvents = Arc<Mutex<Vec<HostFact>>>;

/// The body the fixture worker answers `/ordinary-disconnect` with.
const HELD_BODY: usize = 2 * 1024 * 1024;

/// The kernel buffer each end of a held-response connection is pinned to.
///
/// A client that stops reading holds an ordinary response in the host only
/// while the body outgrows what hyper and the kernel queue for it. An explicit
/// size turns off buffer autotuning, which on Linux grows a loopback send
/// buffer toward `tcp_wmem`'s maximum, 4 MiB by default.
const HELD_SOCKET_BUFFER: u32 = 64 * 1024;

static ACCESS_CAPTURE: OnceLock<AccessEvents> = OnceLock::new();
static ACCESS_CAPTURE_INIT: OnceLock<()> = OnceLock::new();
static FACT_EVENTS: OnceLock<FactEvents> = OnceLock::new();

impl<S> Layer<S> for AccessCapture
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
        if !matches!(
            event.metadata().target(),
            "ripht::access" | "ripht::trace" | "ripht::worker" | "ripht::stream" | "ripht::server"
        ) {
            return;
        }
        let mut fields = BTreeMap::new();
        event.record(&mut AccessFieldCapture(&mut fields));
        self.0.lock().expect("access capture lock").push(fields);
    }
}

struct AccessFieldCapture<'a>(&'a mut BTreeMap<String, String>);

impl Visit for AccessFieldCapture<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_string(), value.to_string());
    }
}

fn access_events() -> AccessEvents {
    let events = ACCESS_CAPTURE
        .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
        .clone();
    ACCESS_CAPTURE_INIT.get_or_init(|| {
        let subscriber = tracing_subscriber::registry().with(AccessCapture(events.clone()));
        tracing::subscriber::set_global_default(subscriber).expect("install access subscriber");
    });
    events
}

fn fact_events() -> FactEvents {
    FACT_EVENTS
        .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
        .clone()
}

async fn start_runtime<I, P>(
    config: PoolConfig,
    commands: Vec<WorkerCommand>,
    init: I,
    resolver: ServeResolver,
) -> Result<HostRuntime<I, P>, RuntimeError>
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
{
    let (runtime, mut facts) =
        HostRuntime::start_with_facts(config, commands, init, resolver).await?;
    let events = fact_events();
    tokio::spawn(async move {
        while let Ok(fact) = facts.receive().await {
            events.lock().expect("fact event lock").push(fact);
        }
    });

    Ok(runtime)
}

fn unique_access_prefix(label: &str) -> String {
    static NEXT_ACCESS_PREFIX: AtomicU64 = AtomicU64::new(1);

    format!(
        "/{label}-{}-{}",
        std::process::id(),
        NEXT_ACCESS_PREFIX.fetch_add(1, Ordering::Relaxed)
    )
}

fn trace_events() -> Vec<RequestTrace> {
    fact_events()
        .lock()
        .expect("fact event lock")
        .iter()
        .filter_map(|fact| match fact {
            HostFact::RequestTraced(trace) => Some(trace.clone()),
            _ => None,
        })
        .collect()
}

fn trace_contains(trace: &RequestTrace, name: &str) -> bool {
    trace.trace.names.iter().any(|candidate| candidate == name)
}

async fn wait_for_trace_count(name: &str, expected: usize) -> Vec<RequestTrace> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let traces = trace_events()
                .into_iter()
                .filter(|trace| trace_contains(trace, name))
                .collect::<Vec<_>>();
            if traces.len() >= expected {
                return traces;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("request trace facts")
}

async fn wait_for_total_traces(expected: usize) -> Vec<RequestTrace> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let traces = trace_events();
            if traces.len() >= expected {
                return traces;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("request trace facts")
}

fn trace_refusal_events() -> Vec<BTreeMap<String, String>> {
    access_events()
        .lock()
        .expect("access capture lock")
        .iter()
        .filter(|event| {
            event
                .get("event")
                .is_some_and(|name| name == "trace.selection_refused")
        })
        .cloned()
        .collect()
}

fn completion_events_for(prefix: &str) -> Vec<RequestCompletion> {
    fact_events()
        .lock()
        .expect("fact event lock")
        .iter()
        .filter_map(|fact| match fact {
            HostFact::RequestCompleted(completion) if completion.path.starts_with(prefix) => {
                Some(completion.clone())
            }
            _ => None,
        })
        .collect()
}

async fn wait_for_completion<F>(prefix: &str, predicate: F) -> RequestCompletion
where
    F: Fn(&RequestCompletion) -> bool,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(event) = completion_events_for(prefix)
                .into_iter()
                .find(|event| predicate(event))
            {
                return event;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("request completion fact")
}

struct TextAdapter {
    body: Vec<u8>,
    fail_request_done: bool,
    fail_finish: bool,
}

struct RequestFrameAdapter(Vec<u8>);

impl RuntimeAdapter<DynamicRequest> for RequestFrameAdapter {
    type Payload = PhpRequestPayload;
    type Response = String;

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if let PhpResponseEvent::Body { bytes } = frame {
            self.0.extend_from_slice(bytes);
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        String::from_utf8(self.0).map_err(|error| {
            RuntimeError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })
    }
}

impl RuntimeAdapter<DynamicRequest> for TextAdapter {
    type Payload = TestPayload;
    type Response = String;

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        self.fail_request_done = request.path == "/background-emit-failure";
        self.fail_finish = request.path == "/background-finish-failure";
        if request.path == "/too-large-for-a-worker" {
            return Err(RuntimeError::RequestPayloadTooLarge {
                length: 2,
                limit: 1,
            });
        }
        Ok(TestPayload { path: request.path })
    }

    fn emit(&mut self, frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if self.fail_request_done && matches!(frame, PhpResponseEvent::RequestDone { .. }) {
            return Err(RuntimeError::Io(std::io::Error::other(
                "injected detached emit failure",
            )));
        }
        if let PhpResponseEvent::Body { bytes } = frame {
            if bytes == b"adapter-fail" {
                return Err(RuntimeError::Io(std::io::Error::other(
                    "injected adapter projection failure",
                )));
            }
            self.body.extend_from_slice(bytes);
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        if self.fail_finish {
            return Err(RuntimeError::Io(std::io::Error::other(
                "injected detached finish failure",
            )));
        }
        String::from_utf8(self.body).map_err(|error| {
            RuntimeError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })
    }
}

struct BlockingAdapter {
    entered: Option<oneshot::Sender<()>>,
    control: mpsc::Receiver<ProjectControl>,
}

enum ProjectControl {
    Continue,
    Abort,
}

impl RuntimeAdapter<&'static str> for BlockingAdapter {
    type Payload = TestPayload;
    type Response = String;

    fn project(&mut self, path: &'static str) -> Result<Self::Payload, RuntimeError> {
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
        }
        match self.control.recv() {
            Ok(ProjectControl::Continue) => Ok(TestPayload {
                path: path.to_string(),
            }),
            Ok(ProjectControl::Abort) | Err(_) => Err(RuntimeError::RequestCanceled),
        }
    }

    fn emit(&mut self, _frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(String::new())
    }
}

struct BlockingDispatch {
    control: Option<mpsc::Sender<ProjectControl>>,
    cancel: Option<oneshot::Sender<()>>,
    result: Option<oneshot::Receiver<Result<String, RuntimeError>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl BlockingDispatch {
    fn start(
        runtime: Arc<HostRuntime<TestInit, TestPayload>>,
        path: &'static str,
    ) -> (oneshot::Receiver<()>, Self) {
        let (entered, entered_rx) = oneshot::channel();
        let (control, project_control) = mpsc::channel();
        let (cancel, canceled) = oneshot::channel();
        let (result, result_rx) = oneshot::channel();
        let runtime_handle = tokio::runtime::Handle::current();
        let thread = thread::spawn(move || {
            let outcome = runtime_handle.block_on(async {
                tokio::select! {
                    result = runtime.dispatch(
                        path,
                        BlockingAdapter {
                            entered: Some(entered),
                            control: project_control,
                        },
                    ) => result,
                    _ = canceled => Err(RuntimeError::RequestCanceled),
                }
            });
            let _ = result.send(outcome);
        });

        (
            entered_rx,
            Self {
                control: Some(control),
                cancel: Some(cancel),
                result: Some(result_rx),
                thread: Some(thread),
            },
        )
    }

    fn continue_project(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.send(ProjectControl::Continue);
        }
    }

    fn abort(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.send(ProjectControl::Abort);
        }
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }

    fn join_thread(&mut self) -> Result<(), BlockingDispatchError> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        thread
            .join()
            .map_err(|_| BlockingDispatchError::ThreadPanicked)
    }

    async fn wait(
        &mut self,
        duration: Duration,
    ) -> Result<Result<String, RuntimeError>, BlockingDispatchError> {
        let Some(result) = self.result.as_mut() else {
            self.abort();
            self.join_thread()?;

            return Err(BlockingDispatchError::ResultClosed);
        };
        match tokio::time::timeout(duration, result).await {
            Ok(Ok(outcome)) => {
                self.result.take();
                self.cancel.take();
                self.join_thread()?;

                Ok(outcome)
            }
            Ok(Err(_)) => {
                self.result.take();
                self.cancel.take();
                match self.join_thread() {
                    Err(error) => Err(error),
                    Ok(()) => Err(BlockingDispatchError::ResultClosed),
                }
            }
            Err(_) => {
                self.abort();
                let Some(result) = self.result.as_mut() else {
                    self.join_thread()?;

                    return Err(BlockingDispatchError::ResultClosed);
                };
                let recovery = tokio::time::timeout(Duration::from_secs(1), result).await;
                match recovery {
                    Ok(Ok(_)) => {
                        self.result.take();
                        self.join_thread()?;

                        Err(BlockingDispatchError::TimedOut)
                    }
                    Ok(Err(_)) => {
                        self.result.take();
                        match self.join_thread() {
                            Err(error) => Err(error),
                            Ok(()) => Err(BlockingDispatchError::ResultClosed),
                        }
                    }
                    Err(_) => {
                        // The dispatch ignored its cancellation, so a join
                        // could wait forever.
                        self.result.take();
                        self.thread.take();

                        Err(BlockingDispatchError::CancellationTimedOut)
                    }
                }
            }
        }
    }
}

impl Drop for BlockingDispatch {
    fn drop(&mut self) {
        self.abort();
        let _ = self.join_thread();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockingDispatchError {
    TimedOut,
    CancellationTimedOut,
    ResultClosed,
    ThreadPanicked,
}

struct PathAdapter(Vec<u8>);

impl RuntimeAdapter<&'static str> for PathAdapter {
    type Payload = TestPayload;
    type Response = String;

    fn project(&mut self, path: &'static str) -> Result<Self::Payload, RuntimeError> {
        Ok(TestPayload {
            path: path.to_string(),
        })
    }

    fn emit(&mut self, frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if let PhpResponseEvent::Body { bytes } = frame {
            self.0.extend_from_slice(bytes);
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        String::from_utf8(self.0).map_err(|error| {
            RuntimeError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })
    }
}

fn command(marker: &Path) -> WorkerCommand {
    command_mode("normal", marker)
}

fn command_mode(mode: &str, marker: &Path) -> WorkerCommand {
    static FIRST_RUN: std::sync::Once = std::sync::Once::new();
    let program = env!("CARGO_BIN_EXE_ripht-host-smoke");

    // macOS checks a new executable on its first run, which can outlast a start limit.
    FIRST_RUN.call_once(|| {
        std::process::Command::new(program)
            .output()
            .expect("run the smoke program");
    });

    WorkerCommand::new(PathBuf::from(program))
        .expect("command")
        .arg("--worker")
        .arg(mode)
        .arg(marker.as_os_str())
}

fn config(workers: u32, queue: u32, timeout: Duration) -> PoolConfig {
    PoolConfig::builder(WorkerCount::Fixed(
        NonZeroU32::new(workers).expect("workers"),
    ))
    .queue(NonZeroU32::new(queue).expect("queue"))
    .max_requests(NonZeroU32::new(100).expect("requests"))
    .request_timeout(timeout)
    .startup_timeout(Duration::from_secs(5))
    .shutdown_grace(Duration::from_millis(50))
    .process_model(ProcessModel::Exec)
    .build()
    .expect("config")
}

fn resolver(temp: &TempDir) -> ServeResolver {
    let public = temp.path().join("public");
    std::fs::create_dir_all(&public).expect("public");
    std::fs::write(public.join("index.php"), "<?php").expect("entry");
    std::fs::write(public.join("asset.txt"), "static-http").expect("asset");
    std::fs::write(public.join("asset.txt.gz"), "gzip-http").expect("gzip asset");

    ServeResolver::new(temp.path(), &ResolverConfig::default()).expect("resolver")
}

fn resolver_with_access_prefix(temp: &TempDir, prefix: &str) -> ServeResolver {
    let resolver = resolver(temp);
    let relative = prefix.trim_start_matches('/');
    let directory = temp.path().join("public").join(relative);
    std::fs::create_dir_all(&directory).expect("access directory");
    std::fs::write(directory.join("asset.txt"), "static-http").expect("access asset");
    resolver
}

async fn request(address: std::net::SocketAddr, path: &str) -> String {
    request_method(address, "GET", path).await
}

async fn raw_request(address: std::net::SocketAddr, request: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream.write_all(request.as_bytes()).await.expect("request");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("response");

    String::from_utf8(response).expect("HTTP text")
}

fn assert_has_date(response: &str) {
    let value = response
        .lines()
        .find_map(|line| line.strip_prefix("date: "))
        .expect("response Date header");

    httpdate::parse_http_date(value).expect("valid HTTP Date header");
}

async fn request_method(address: std::net::SocketAddr, method: &str, path: &str) -> String {
    request_body(address, method, path, &[]).await
}

async fn request_body(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
) -> String {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
                .as_bytes(),
        )
        .await
        .expect("write request");
    stream.write_all(body).await.expect("write body");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read response");

    String::from_utf8(response).expect("HTTP text")
}

async fn server(
    runtime: Arc<HostRuntime<TestInit, TestPayload>>,
) -> (
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), RuntimeError>>,
) {
    server_with_config(
        runtime,
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit"))
            .with_status_path("/_ripht/status")
            .expect("status path"),
    )
    .await
}

async fn server_with_config(
    runtime: Arc<HostRuntime<TestInit, TestPayload>>,
    config: HostRouterConfig,
) -> (
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), RuntimeError>>,
) {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0")
        .await
        .expect("listener");

    serve_on(listener, runtime, config)
}

/// A server whose connections send through a [`HELD_SOCKET_BUFFER`] kernel
/// buffer; accepted sockets inherit the listener's.
fn held_response_server(
    runtime: Arc<HostRuntime<TestInit, TestPayload>>,
    config: HostRouterConfig,
) -> (
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), RuntimeError>>,
) {
    let socket = tokio::net::TcpSocket::new_v4().expect("listener socket");

    socket
        .set_send_buffer_size(HELD_SOCKET_BUFFER)
        .expect("pin the send buffer");
    socket
        .bind(std::net::SocketAddr::from(([0, 0, 0, 0], 0)))
        .expect("bind the listener");

    serve_on(socket.listen(1024).expect("listen"), runtime, config)
}

/// A connection with a [`HELD_SOCKET_BUFFER`] receive buffer.
async fn held_connection(address: std::net::SocketAddr) -> tokio::net::TcpStream {
    let socket = tokio::net::TcpSocket::new_v4().expect("client socket");

    socket
        .set_recv_buffer_size(HELD_SOCKET_BUFFER)
        .expect("pin the receive buffer");
    socket
        .connect(address)
        .await
        .expect("held response connection")
}

fn serve_on(
    listener: tokio::net::TcpListener,
    runtime: Arc<HostRuntime<TestInit, TestPayload>>,
    config: HostRouterConfig,
) -> (
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), RuntimeError>>,
) {
    let router = host_router(
        runtime,
        || TextAdapter {
            body: Vec::new(),
            fail_request_done: false,
            fail_finish: false,
        },
        config,
    );
    let bound = listener.local_addr().expect("address");
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], bound.port()));
    let (shutdown, signal) = oneshot::channel();
    let task = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    (address, shutdown, task)
}

async fn read_until(stream: &mut tokio::net::TcpStream, needle: &[u8]) -> Vec<u8> {
    let mut response = Vec::new();
    let found = tokio::time::timeout(Duration::from_secs(2), async {
        let mut chunk = [0_u8; 4096];
        while !response
            .windows(needle.len())
            .any(|window| window == needle)
        {
            let read = stream.read(&mut chunk).await.expect("read response");
            assert_ne!(read, 0, "response closed before expected bytes");
            response.extend_from_slice(&chunk[..read]);
        }
    })
    .await;
    assert!(
        found.is_ok(),
        "no {:?} within 2 s; received {} bytes: {:?}",
        String::from_utf8_lossy(needle),
        response.len(),
        String::from_utf8_lossy(&response[..response.len().min(512)])
    );

    response
}

async fn wait_for_worker_idle<I, P>(runtime: &HostRuntime<I, P>)
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        while runtime.snapshot().expect("host snapshot").workers()[0].state
            != ripht_host::WorkerState::Idle
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker idle");
}

fn marker_contains(marker: &Path, event: &str) -> bool {
    std::fs::read_to_string(marker_events(marker))
        .is_ok_and(|contents| contents.lines().any(|line| line == event))
}

fn marker_events(marker: &Path) -> PathBuf {
    PathBuf::from(format!("{}.events", marker.display()))
}

async fn wait_for_marker(marker: &Path, event: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !marker_contains(marker, event) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker marker event");
}

async fn wait_for_marker_count(marker: &Path, event: &str, expected: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let count = std::fs::read_to_string(marker_events(marker)).map_or(0, |contents| {
                contents.lines().filter(|line| *line == event).count()
            });
            if count >= expected {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker marker count");
}

fn signal_marker(marker: &Path, suffix: &str) {
    std::fs::write(format!("{}.{}", marker.display(), suffix), b"ready").expect("worker signal");
}

/// Only the development server answers a miss with php's error page.
#[tokio::test]
async fn a_missing_script_is_a_plain_not_found() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    resolver(&temp);
    let mut resolver_config = ResolverConfig::default();
    resolver_config.mode = ripht_host::ServeMode::ScriptFile;
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            ServeResolver::new(temp.path(), &resolver_config).expect("resolver"),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    let response = request(address, "/missing.php").await;
    assert!(response.starts_with("HTTP/1.1 404"), "{response}");
    assert!(response.ends_with("\r\n\r\nnot found\n"), "{response}");

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// A directory linked into the document root from outside it is served only
/// when the development server allows links.
#[tokio::test]
async fn the_development_server_serves_through_a_link_out_of_the_root_only_under_allow() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let public = temp.path().join("public");
    let storage = temp.path().join("storage");
    std::fs::create_dir_all(&public).expect("public");
    std::fs::create_dir_all(&storage).expect("storage");
    std::fs::write(storage.join("app.css"), "linked-css").expect("css");
    std::fs::write(storage.join("run.php"), "<?php").expect("script");
    std::os::unix::fs::symlink("../storage", public.join("storage")).expect("storage link");

    for symlinks in [
        ripht_host::SymlinkPolicy::Allow,
        ripht_host::SymlinkPolicy::Deny,
    ] {
        let mut resolver_config = ResolverConfig::default();
        resolver_config.mode = ripht_host::ServeMode::DevelopmentServer;
        resolver_config.symlinks = symlinks;
        let runtime = Arc::new(
            start_runtime(
                config(1, 1, Duration::from_secs(5)),
                vec![command(&marker)],
                TestInit {
                    application: "http",
                },
                ServeResolver::new(temp.path(), &resolver_config).expect("resolver"),
            )
            .await
            .expect("runtime"),
        );
        let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

        let css = request(address, "/storage/app.css").await;
        if symlinks == ripht_host::SymlinkPolicy::Allow {
            assert!(css.starts_with("HTTP/1.1 200"), "{css}");
            assert!(css.ends_with("\r\n\r\nlinked-css"), "{css}");
        } else {
            assert!(css.starts_with("HTTP/1.1 404"), "{css}");
            let script = request(address, "/storage/run.php").await;
            assert!(script.starts_with("HTTP/1.1 404"), "{script}");
        }

        shutdown.send(()).expect("server shutdown");
        task.await.expect("server task").expect("server");
        runtime
            .shutdown(ShutdownRequest::forced(Some("test".to_string())))
            .await
            .expect("runtime shutdown");
    }
}

#[tokio::test]
async fn dynamic_http_projects_buffered_headers_and_lengths() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    let ordinary = request(address, "/ordinary").await;
    assert!(ordinary.starts_with("HTTP/1.1 201"));
    assert!(ordinary.contains("content-length: 8"));
    assert!(ordinary.contains("set-cookie: one=1"));
    assert!(ordinary.contains("set-cookie: two=2"));
    assert!(ordinary.ends_with("ordinary"));

    let head = request_method(address, "HEAD", "/ordinary").await;
    assert!(head.starts_with("HTTP/1.1 201"));
    assert!(head.contains("content-length: 8"));
    assert!(head.ends_with("\r\n\r\n"));

    for path in ["/content-length-mismatch", "/transfer-encoding"] {
        let response = request(address, path).await;
        assert!(response.starts_with("HTTP/1.1 502"), "{path}: {response}");
        wait_for_worker_idle(runtime.as_ref()).await;
        assert!(
            request(address, "/follow-up")
                .await
                .starts_with("HTTP/1.1 200")
        );
    }

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// A header map holds 24,576 names, and the server needs some for itself.
#[tokio::test]
async fn a_response_with_too_many_headers_is_refused_and_logged() {
    let events = access_events();
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let worker = || runtime.snapshot().expect("host snapshot").workers()[0].pid;
    let pid = worker();

    let refused = request(address, "/many-headers").await;

    assert!(refused.starts_with("HTTP/1.1 502"), "{refused:?}");
    assert!(
        events
            .lock()
            .expect("access capture lock")
            .iter()
            .any(|event| {
                event.get("event").map(String::as_str) == Some("response.refused")
                    && event.get("message").map(String::as_str)
                        == Some("PHP response mapping failed: worker response has too many headers")
            })
    );
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );
    assert_eq!(worker(), pid);

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn ordinary_response_waits_for_response_end_and_enforces_host_buffer_limit() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let router_config =
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("request body limit"))
            .response_buffer_limit(NonZeroUsize::new(8).expect("response buffer limit"));
    let (address, shutdown, task) = server_with_config(Arc::clone(&runtime), router_config).await;

    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(
            b"GET /ordinary-barrier HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("request");
    wait_for_marker(&marker, "ordinary_body").await;
    let mut byte = [0_u8; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(100), stream.read(&mut byte))
            .await
            .is_err(),
        "ordinary headers escaped before response_end"
    );
    std::fs::write(format!("{}.ordinary_end", marker.display()), "response end")
        .expect("response-end signal");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut response))
        .await
        .expect("ordinary completion")
        .expect("ordinary response");
    let response = String::from_utf8(response).expect("HTTP response");
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains("content-length: 8"));
    assert!(response.ends_with("ordinary"));
    wait_for_worker_idle(runtime.as_ref()).await;

    let overflow = request(address, "/buffer-overflow").await;
    assert!(overflow.starts_with("HTTP/1.1 502"));
    wait_for_worker_idle(runtime.as_ref()).await;
    let follow_up = request(address, "/ordinary").await;
    assert!(follow_up.starts_with("HTTP/1.1 201"));
    assert!(follow_up.ends_with("ordinary"));

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn ordinary_response_lease_releases_at_exact_body_boundary_after_drain() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "response-buffer-boundary",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let router_config =
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("request body limit"))
            .response_buffer_budget(NonZeroUsize::new(8).expect("exact response budget"));
    let (address, shutdown, task) = server_with_config(Arc::clone(&runtime), router_config).await;

    let first = request(address, "/ordinary").await;
    assert!(first.starts_with("HTTP/1.1 201"));
    assert!(first.ends_with("ordinary"));
    wait_for_worker_idle(runtime.as_ref()).await;

    let second = request(address, "/ordinary").await;
    assert!(second.starts_with("HTTP/1.1 201"));
    assert!(second.ends_with("ordinary"));

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn aggregate_response_buffer_rejects_held_body_and_recovers_after_close() {
    access_events();
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(2, 2, Duration::from_secs(5)),
            vec![command(&marker), command(&marker)],
            TestInit {
                application: "response-buffer-budget",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let router_config =
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("request body limit"))
            .response_buffer_budget(
                NonZeroUsize::new(HELD_BODY).expect("aggregate response budget"),
            );
    let (address, shutdown, task) = held_response_server(Arc::clone(&runtime), router_config);

    let mut held = held_connection(address).await;
    held.write_all(
        b"GET /ordinary-disconnect HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await
    .expect("held response request");
    let headers = read_until(&mut held, b"\r\n\r\n").await;
    assert!(
        headers.starts_with(b"HTTP/1.1 200"),
        "held response headers: {}",
        String::from_utf8_lossy(&headers)
    );
    wait_for_marker(&marker, "ordinary_response_end").await;

    let started = std::time::Instant::now();
    let rejected = request(address, "/budget-overload").await;
    assert!(rejected.starts_with("HTTP/1.1 503"));
    assert!(rejected.ends_with("dynamic response unavailable\n"));
    assert!(started.elapsed() < Duration::from_secs(2));
    let completion = wait_for_completion("/budget-overload", |completion| {
        completion.path == "/budget-overload"
            && completion.status_code == 503
            && completion.outcome == ripht_host::RequestOutcome::ResponseBufferExhausted
    })
    .await;
    assert_eq!(completion.route, ripht_host::RequestRoute::FrontController);

    // The budget comes back with the client, while its script still runs.
    drop(held);
    let recovered = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = request(address, "/ordinary").await;
            if !response.starts_with("HTTP/1.1 503") {
                return response;
            }
        }
    })
    .await
    .expect("the budget comes back");
    assert!(recovered.starts_with("HTTP/1.1 201"), "{recovered}");
    assert!(recovered.ends_with("ordinary"));
    signal_marker(&marker, "ordinary_done");

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn held_semantic_streams_ignore_flush_without_permitting_no_body_bytes() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    let head = request_method(address, "HEAD", "/sse-head-flush").await;
    assert!(head.starts_with("HTTP/1.1 200"));
    assert!(!head.contains("content-length"), "{head}");
    assert!(head.ends_with("\r\n\r\n"));
    for (path, status) in [
        ("/sse-204-flush", "204"),
        ("/sse-205-flush", "205"),
        ("/sse-304-flush", "304"),
    ] {
        let response = request(address, path).await;
        assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
        assert!(response.ends_with("\r\n\r\n"));
    }
    wait_for_worker_idle(runtime.as_ref()).await;
    let held = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    assert_eq!(held.generation, original.generation);
    assert_eq!(held.pid, original.pid);

    let flush = request(address, "/ordinary-flush").await;
    assert!(flush.starts_with("HTTP/1.1 502"));
    wait_for_worker_idle(runtime.as_ref()).await;
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// A traced request completes, is observed, and does not cost the worker.
///
/// The pid and generation assertions are the load-bearing ones: without them a
/// killed-and-respawned worker still returns a correct response, because the
/// body is complete before the trace frame is even read.
#[tokio::test]
async fn a_traced_request_is_observed_without_replacing_the_worker() {
    // Installs the capture subscriber before any request runs; the trace event
    // is only observable if the layer is live when it is emitted.
    access_events();

    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker).function_tracing(true)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    assert_eq!(
        runtime
            .set_trace_patterns(TracePatterns::from_lists(
                vec!["App\\Http\\Kernel::handle".to_string()],
                Vec::new(),
            ))
            .await
            .expect("trace selection"),
        1
    );
    let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let prior_traces = trace_events()
        .into_iter()
        .filter(|trace| trace_contains(trace, "App\\Http\\Kernel::handle"))
        .count();
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    let traced = request(address, "/trace").await;
    assert!(
        traced.starts_with("HTTP/1.1 200"),
        "a traced request must serve its response: {traced}"
    );
    assert!(
        traced.ends_with("traced"),
        "body must survive the trace frame"
    );
    wait_for_worker_idle(runtime.as_ref()).await;

    let after_trace = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    assert_eq!(after_trace.pid, original.pid, "worker was replaced");
    assert_eq!(after_trace.generation, original.generation);

    // The fixture aborts before headers, so the host has nothing to relay and
    // synthesizes 502 — the contract `/response-abort` already pins. What
    // matters is that the trailing trace does not turn that into a worker kill.
    let aborted = request(address, "/trace-abort").await;
    assert!(
        aborted.starts_with("HTTP/1.1 502"),
        "an aborted traced request still completes: {aborted}"
    );
    wait_for_worker_idle(runtime.as_ref()).await;

    let after_abort = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    assert_eq!(
        after_abort.pid, original.pid,
        "worker was replaced on abort"
    );
    assert_eq!(after_abort.generation, original.generation);

    // Surviving is not the same as delivering: a host that validated the frame
    // and dropped it would pass every assertion above.
    // Filtered by the fixture's own function name rather than counted globally:
    // the capture is process-wide and shared with every other test in the
    // binary.
    let traces = wait_for_trace_count("App\\Http\\Kernel::handle", prior_traces + 2).await;

    assert_eq!(
        traces.len(),
        prior_traces + 2,
        "both requests must render a call tree"
    );
    for trace in &traces[prior_traces..] {
        assert_eq!(trace.trace.nodes.len(), 1);
        assert_eq!(trace.trace.dropped, 0);
    }

    assert_eq!(
        runtime
            .set_trace_patterns(TracePatterns::default())
            .await
            .expect("clear trace selection"),
        2
    );
    assert!(request(address, "/trace").await.starts_with("HTTP/1.1 200"));
    wait_for_worker_idle(runtime.as_ref()).await;
    assert_eq!(
        trace_events()
            .into_iter()
            .filter(|trace| trace_contains(trace, "App\\Http\\Kernel::handle"))
            .count(),
        prior_traces + 2,
        "an empty selection did not clear tracing"
    );

    assert_eq!(
        runtime
            .set_trace_patterns(TracePatterns::from_lists(
                vec!["App\\*".to_string()],
                Vec::new(),
            ))
            .await
            .expect("broad trace selection"),
        3
    );
    assert_eq!(
        runtime
            .set_trace_patterns(TracePatterns::from_lists(
                vec!["App\\*".to_string()],
                vec!["App\\Http\\Kernel::handle".to_string()],
            ))
            .await
            .expect("newer trace selection"),
        4
    );
    assert!(request(address, "/trace").await.starts_with("HTTP/1.1 200"));
    wait_for_worker_idle(runtime.as_ref()).await;
    assert_eq!(
        trace_events()
            .into_iter()
            .filter(|trace| trace_contains(trace, "App\\Http\\Kernel::handle"))
            .count(),
        prior_traces + 2,
        "an older selection displaced the newer generation"
    );

    assert_eq!(
        runtime
            .set_trace_patterns(TracePatterns::from_lists(
                vec!["App\\Http\\Kernel::handle".to_string()],
                Vec::new(),
            ))
            .await
            .expect("replacement trace selection"),
        5
    );
    assert!(request(address, "/crash").await.starts_with("HTTP/1.1 502"));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = runtime.snapshot().expect("host snapshot");
            if status.workers()[0].generation != original.generation
                && status.workers()[0].state == ripht_host::WorkerState::Idle
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replacement worker ready");
    let replacement = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    assert_ne!(replacement.pid, original.pid);
    assert!(request(address, "/trace").await.starts_with("HTTP/1.1 200"));
    wait_for_worker_idle(runtime.as_ref()).await;
    assert_eq!(
        wait_for_trace_count("App\\Http\\Kernel::handle", prior_traces + 3)
            .await
            .len(),
        prior_traces + 3,
        "replacement worker missed the current trace selection"
    );

    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200"),
        "the same worker serves the next request"
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn a_spawned_worker_receives_the_selection_updated_while_it_was_starting() {
    access_events();

    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command_mode("blocked-replacement-ready", &marker).function_tracing(true)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    assert_eq!(
        runtime
            .set_trace_patterns(TracePatterns::from_lists(
                vec!["Previous\\*".to_string()],
                Vec::new(),
            ))
            .await
            .expect("initial selection"),
        1
    );
    assert!(request(address, "/crash").await.starts_with("HTTP/1.1 502"));
    wait_for_marker(&marker, "replacement_waiting").await;

    assert_eq!(
        runtime
            .set_trace_patterns(TracePatterns::from_lists(
                vec!["App\\Http\\Kernel::handle".to_string()],
                Vec::new(),
            ))
            .await
            .expect("selection while worker starts"),
        2
    );
    signal_marker(&marker, "ready");
    wait_for_worker_idle(runtime.as_ref()).await;
    let replacement = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    assert_ne!(replacement.pid, original.pid);

    let prior_traces = trace_events().len();
    assert!(request(address, "/trace").await.starts_with("HTTP/1.1 200"));
    wait_for_worker_idle(runtime.as_ref()).await;
    let traces = wait_for_total_traces(prior_traces + 1).await;
    assert_eq!(traces.len(), prior_traces + 1);
    assert!(
        traces
            .last()
            .is_some_and(|trace| trace_contains(trace, "App\\Http\\Kernel::handle"))
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn an_oversized_selection_is_rejected_before_replacing_the_current_generation() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime: HostRuntime<TestInit, TestPayload> = start_runtime(
        config(1, 1, Duration::from_secs(5)),
        vec![command(&marker).function_tracing(true)],
        TestInit {
            application: "http",
        },
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();

    let error = runtime
        .set_trace_patterns(TracePatterns::from_lists(
            vec!["X".repeat(TRACE_CONFIGURATION_FRAME_LIMIT)],
            Vec::new(),
        ))
        .await
        .expect_err("oversized selection");
    assert!(matches!(
        error,
        RuntimeError::Protocol(ProtocolError::FrameTooLarge {
            limit: TRACE_CONFIGURATION_FRAME_LIMIT,
            ..
        })
    ));
    assert_eq!(
        runtime
            .set_trace_patterns(TracePatterns::from_lists(
                vec!["App\\Http\\Kernel::handle".to_string()],
                Vec::new(),
            ))
            .await
            .expect("first valid selection"),
        1,
        "a refused frame must not consume or replace the desired generation"
    );
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0].pid,
        original.pid
    );

    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn a_nonreading_worker_is_replaced_with_the_durable_trace_generation() {
    access_events();

    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(2, 2, Duration::from_secs(5)),
            vec![
                command_mode("no-read-once-hold", &marker).function_tracing(true),
                command_mode("hold-request", &marker).function_tracing(true),
            ],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let original = runtime
        .snapshot()
        .expect("host snapshot")
        .workers()
        .to_vec();

    let mut delivery_failed = false;
    for index in 0..64 {
        let selection = TracePatterns::from_lists(
            vec![
                "App\\Http\\Kernel::handle".to_string(),
                format!("Trace\\Fill\\{index}\\{}", "X".repeat(48 * 1024)),
            ],
            Vec::new(),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            runtime.set_trace_patterns(selection),
        )
        .await
        .expect("trace setter must remain bounded");
        match result {
            Err(RuntimeError::TraceDelivery {
                revision: _,
                failed_slots,
            }) => {
                assert_eq!(failed_slots, vec![0]);
                delivery_failed = true;
                break;
            }
            other => {
                other.expect("trace selection before pipe fills");
            }
        }
    }
    assert!(delivery_failed, "worker input pipe must fill");
    let status = runtime.snapshot().expect("host snapshot");
    assert_ne!(status.workers()[0].state, ripht_host::WorkerState::Idle);
    assert_eq!(status.workers()[1].pid, original[1].pid);

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let worker = runtime.snapshot().expect("host snapshot").workers()[0].clone();
            if worker.state == ripht_host::WorkerState::Idle && worker.pid != original[0].pid {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replacement with durable selection");

    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let prior_traces = trace_events().len();
    let traced_one = tokio::spawn(request(address, "/trace-hold"));
    let traced_two = tokio::spawn(request(address, "/trace-hold"));
    wait_for_marker_count(&marker, "trace_entered", 2).await;
    signal_marker(&marker, "trace_release");
    assert!(
        traced_one
            .await
            .expect("first trace request")
            .starts_with("HTTP/1.1 200")
    );
    assert!(
        traced_two
            .await
            .expect("second trace request")
            .starts_with("HTTP/1.1 200")
    );
    wait_for_worker_idle(runtime.as_ref()).await;
    assert_eq!(
        wait_for_total_traces(prior_traces + 2).await.len(),
        prior_traces + 2
    );
    let identities = std::fs::read_to_string(marker_events(&marker))
        .expect("worker marker")
        .lines()
        .filter(|line| line.starts_with("trace_identity:"))
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(identities.len(), 2);
    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    tokio::time::timeout(
        Duration::from_secs(10),
        runtime.shutdown(ShutdownRequest::forced(Some("test".to_string()))),
    )
    .await
    .expect("bounded shutdown")
    .expect("runtime shutdown");
}

#[tokio::test]
async fn a_leased_nonreader_is_recycled_after_its_request_boundary() {
    access_events();

    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(10)),
            vec![command_mode("hold-response-no-read", &marker).function_tracing(true)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let held = tokio::spawn(request(address, "/hold"));
    wait_for_marker_count(&marker, "hold_entered", 1).await;

    let mut delivery_failed = false;
    for index in 0..64 {
        let selection = TracePatterns::from_lists(
            vec![
                "App\\Http\\Kernel::handle".to_string(),
                format!("Trace\\Fill\\{index}\\{}", "X".repeat(48 * 1024)),
            ],
            Vec::new(),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            runtime.set_trace_patterns(selection),
        )
        .await
        .expect("trace setter must remain bounded");
        match result {
            Err(RuntimeError::TraceDelivery { failed_slots, .. }) => {
                assert_eq!(failed_slots, vec![0]);
                delivery_failed = true;
                break;
            }
            other => {
                other.expect("trace selection before pipe fills");
            }
        }
    }
    assert!(delivery_failed, "leased worker input pipe must fill");
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0].state,
        ripht_host::WorkerState::Leased
    );

    signal_marker(&marker, "release");
    wait_for_marker_count(&marker, "response_sent", 1).await;
    let response = tokio::time::timeout(Duration::from_secs(12), held)
        .await
        .expect("request deadline bounds blocked input cleanup")
        .expect("held request task");
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("/hold"));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let worker = runtime.snapshot().expect("host snapshot").workers()[0].clone();
            if worker.state == ripht_host::WorkerState::Idle && worker.pid != original.pid {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deferred recycle and replacement");

    let prior_traces = trace_events().len();
    let traced = tokio::spawn(request(address, "/trace-hold"));
    wait_for_marker_count(&marker, "trace_entered", 1).await;
    signal_marker(&marker, "trace_release");
    assert!(
        traced
            .await
            .expect("trace request task")
            .starts_with("HTTP/1.1 200")
    );
    wait_for_worker_idle(runtime.as_ref()).await;
    assert_eq!(
        wait_for_total_traces(prior_traces + 1).await.len(),
        prior_traces + 1
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    tokio::time::timeout(
        Duration::from_secs(10),
        runtime.shutdown(ShutdownRequest::forced(Some("test".to_string()))),
    )
    .await
    .expect("bounded shutdown")
    .expect("runtime shutdown");
}

#[tokio::test]
async fn a_selection_fans_out_to_two_leased_workers_before_their_next_requests() {
    access_events();

    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(2, 2, Duration::from_secs(10)),
            vec![
                command_mode("hold-request", &marker).function_tracing(true),
                command_mode("hold-request", &marker).function_tracing(true),
            ],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let original = runtime
        .snapshot()
        .expect("host snapshot")
        .workers()
        .iter()
        .map(|worker| (worker.slot_id, worker.generation, worker.pid))
        .collect::<Vec<_>>();

    let held_one = tokio::spawn(request(address, "/hold"));
    let held_two = tokio::spawn(request(address, "/hold"));
    wait_for_marker_count(&marker, "hold_entered", 2).await;

    let configuring = {
        let runtime = Arc::clone(&runtime);
        tokio::spawn(async move {
            runtime
                .set_trace_patterns(TracePatterns::from_lists(
                    vec!["App\\Http\\Kernel::handle".to_string()],
                    Vec::new(),
                ))
                .await
        })
    };
    assert_eq!(
        configuring
            .await
            .expect("configuration task")
            .expect("selection fanout"),
        1
    );
    let configured = runtime
        .snapshot()
        .expect("host snapshot")
        .workers()
        .iter()
        .map(|worker| (worker.slot_id, worker.generation, worker.pid))
        .collect::<Vec<_>>();
    assert_eq!(configured, original);

    let prior_traces = trace_events().len();
    let traced_one = tokio::spawn(request(address, "/trace-hold"));
    let traced_two = tokio::spawn(request(address, "/trace-hold"));
    signal_marker(&marker, "release");

    for held in [held_one, held_two] {
        let response = held.await.expect("held request task");
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.ends_with("/hold"));
    }
    wait_for_marker_count(&marker, "trace_entered", 2).await;
    signal_marker(&marker, "trace_release");
    assert!(
        traced_one
            .await
            .expect("first trace request")
            .starts_with("HTTP/1.1 200")
    );
    assert!(
        traced_two
            .await
            .expect("second trace request")
            .starts_with("HTTP/1.1 200")
    );
    wait_for_worker_idle(runtime.as_ref()).await;
    let traces = wait_for_total_traces(prior_traces + 2).await;
    assert_eq!(traces.len(), prior_traces + 2);
    let identities = std::fs::read_to_string(marker_events(&marker))
        .expect("worker marker")
        .lines()
        .filter(|line| line.starts_with("trace_identity:"))
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        identities.len(),
        2,
        "both leased workers must apply generation 1"
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn an_unarmed_worker_reports_trace_refusal_without_replacement() {
    access_events();

    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command_mode("unarmed-trace", &marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let prior_refusals = trace_refusal_events().len();
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    runtime
        .set_trace_patterns(TracePatterns::from_lists(
            vec!["App\\Http\\Kernel::handle".to_string()],
            Vec::new(),
        ))
        .await
        .expect("trace selection");
    assert!(
        request(address, "/ordinary")
            .await
            .starts_with("HTTP/1.1 201")
    );
    wait_for_worker_idle(runtime.as_ref()).await;

    let after = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    assert_eq!(after.pid, original.pid, "refusal replaced the worker");
    assert_eq!(after.generation, original.generation);
    let refusals = trace_refusal_events();
    assert_eq!(refusals.len(), prior_refusals + 1);
    let refusal = refusals.last().expect("refusal event");
    assert_eq!(refusal.get("trace_revision").map(String::as_str), Some("1"));
    assert!(
        refusal
            .get("refusal")
            .is_some_and(|reason| reason.contains("ObserverNotRegistered"))
    );

    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );
    wait_for_worker_idle(runtime.as_ref()).await;
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0].pid,
        original.pid
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn a_refusal_generation_is_valid_only_at_its_first_request_boundary() {
    for (mode, first_refuses) in [
        ("repeat-trace-refusal", true),
        ("late-trace-refusal", false),
    ] {
        let temp = TempDir::new().expect("tempdir");
        let marker = temp.path().join("pids");
        let runtime = Arc::new(
            start_runtime(
                config(1, 1, Duration::from_secs(5)),
                vec![command_mode(mode, &marker)],
                TestInit {
                    application: "http",
                },
                resolver(&temp),
            )
            .await
            .expect("runtime"),
        );
        let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();
        let prior_refusals = trace_refusal_events().len();
        let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

        runtime
            .set_trace_patterns(TracePatterns::from_lists(
                vec!["App\\Http\\Kernel::handle".to_string()],
                Vec::new(),
            ))
            .await
            .expect("trace selection");
        assert!(
            request(address, "/ordinary")
                .await
                .starts_with("HTTP/1.1 201")
        );
        wait_for_worker_idle(runtime.as_ref()).await;
        assert_eq!(
            trace_refusal_events().len(),
            prior_refusals + usize::from(first_refuses)
        );

        assert!(
            request(address, "/follow-up")
                .await
                .starts_with("HTTP/1.1 502"),
            "{mode} accepted a refusal after its one request boundary"
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = runtime.snapshot().expect("host snapshot");
                let worker = &snapshot.workers()[0];
                if worker.state == ripht_host::WorkerState::Idle && worker.pid != original.pid {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("replacement after stale refusal");

        shutdown.send(()).expect("server shutdown");
        task.await.expect("server task").expect("server");
        runtime
            .shutdown(ShutdownRequest::forced(Some("test".to_string())))
            .await
            .expect("runtime shutdown");
    }
}

#[tokio::test]
async fn detached_projection_failures_are_observable_and_recoverable() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    for (path, expected) in [
        ("/background-emit-failure", 1),
        ("/background-finish-failure", 2),
    ] {
        let response = request(address, path).await;
        assert!(response.starts_with("HTTP/1.1 200"));
        tokio::time::timeout(Duration::from_secs(10), async {
            while runtime
                .snapshot()
                .expect("host snapshot")
                .background_failures()
                != expected
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background failure observation");
        wait_for_worker_idle(runtime.as_ref()).await;
        assert!(
            request(address, "/follow-up")
                .await
                .starts_with("HTTP/1.1 200")
        );
    }
    let status = request(address, "/_ripht/status").await;
    assert!(status.contains("\"background_failures\":2"));

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn a_script_goes_on_when_its_client_leaves_the_download() {
    access_events();
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(30)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let (address, shutdown, task) = held_response_server(
        Arc::clone(&runtime),
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit")),
    );
    let mut stream = held_connection(address).await;
    stream
        .write_all(b"GET /ordinary-disconnect HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    let _ = read_until(&mut stream, b"\r\n\r\n").await;
    wait_for_marker(&marker, "ordinary_response_end").await;
    drop(stream);

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_ne!(
        runtime.snapshot().expect("host snapshot").workers()[0].state,
        ripht_host::WorkerState::Idle
    );
    signal_marker(&marker, "ordinary_done");
    let completion = wait_for_completion("/ordinary-disconnect", |completion| {
        completion.outcome == ripht_host::RequestOutcome::ClientClosed
    })
    .await;
    assert_eq!(completion.status_code, 200);
    wait_for_worker_idle(runtime.as_ref()).await;
    let recovered = runtime.snapshot().expect("host snapshot");
    assert_eq!(recovered.workers()[0].generation, original.generation);
    assert_eq!(recovered.workers()[0].pid, original.pid);
    assert_eq!(
        recovered.workers()[0].request_count,
        original.request_count + 1
    );
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn sse_flush_order_is_incremental_and_response_end_precedes_request_done() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(b"GET /sse-barrier HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("request");
    let first = read_until(&mut stream, b"data: first\n\n").await;
    assert!(String::from_utf8_lossy(&first).starts_with("HTTP/1.1 200"));
    assert!(
        !first
            .windows(b"data: second\n".len())
            .any(|window| window == b"data: second\n")
    );
    wait_for_marker(&marker, "sse_first").await;
    std::fs::write(format!("{}.continue", marker.display()), "continue").expect("continue signal");
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut rest))
        .await
        .expect("stream completion")
        .expect("read remainder");
    assert!(
        rest.windows(b"data: second\n".len())
            .any(|window| window == b"data: second\n")
    );
    wait_for_worker_idle(runtime.as_ref()).await;

    for path in ["/response-end-barrier", "/sse-end-barrier"] {
        let completed = tokio::time::timeout(Duration::from_secs(1), request(address, path))
            .await
            .unwrap_or_else(|_| panic!("{path} is still open after response_end"));
        assert!(completed.starts_with("HTTP/1.1 200"));
        assert_eq!(
            runtime.snapshot().expect("host snapshot").workers()[0].state,
            ripht_host::WorkerState::Leased
        );
        assert_eq!(runtime.snapshot().expect("host snapshot").queued(), 0);
        signal_marker(&marker, "done");
        wait_for_worker_idle(runtime.as_ref()).await;
        std::fs::remove_file(format!("{}.done", marker.display())).expect("clear the signal");
    }

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn quiet_sse_disconnect_controls_cleanup_and_restores_exact_capacity() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let original = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(b"GET /sse-disconnect HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    let _ = read_until(&mut stream, b"data: first\n\n").await;
    drop(stream);

    wait_for_marker(&marker, "client_closed").await;
    wait_for_marker(&marker, "report_client_closed").await;
    wait_for_worker_idle(runtime.as_ref()).await;
    let recovered = runtime.snapshot().expect("host snapshot");
    assert_eq!(recovered.queued(), 0);
    assert_eq!(recovered.workers()[0].generation, original.generation);
    assert_eq!(recovered.workers()[0].pid, original.pid);
    assert_eq!(
        recovered.workers()[0].request_count,
        original.request_count + 1
    );
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// `HEAD` has its whole answer once the worker sent the headers. An ordinary
/// script runs on, but an event stream may never end, so it stops as if its
/// client had left.
#[tokio::test]
async fn a_head_request_is_answered_by_the_headers() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let head = async |path| {
        tokio::time::timeout(
            Duration::from_secs(2),
            request_method(address, "HEAD", path),
        )
        .await
        .unwrap_or_else(|_| panic!("{path} is unanswered while its script runs"))
    };

    let stream = head("/sse-disconnect").await;
    assert!(stream.starts_with("HTTP/1.1 200"), "{stream}");
    wait_for_marker(&marker, "client_closed").await;
    wait_for_worker_idle(runtime.as_ref()).await;

    let ordinary = head("/ordinary-barrier").await;
    assert!(ordinary.starts_with("HTTP/1.1 200"), "{ordinary}");
    wait_for_marker(&marker, "ordinary_body").await;
    signal_marker(&marker, "ordinary_end");
    let completion = wait_for_completion("/ordinary-barrier", |completion| {
        completion.method == "HEAD"
    })
    .await;
    assert_eq!(
        completion.outcome,
        ripht_host::RequestOutcome::Completed,
        "{completion:?}"
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn malformed_and_aborted_responses_fail_at_the_correct_commit_boundary() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    let before_abort = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let response = request(address, "/response-abort").await;
    assert!(response.starts_with("HTTP/1.1 502"));
    wait_for_worker_idle(runtime.as_ref()).await;
    let after_abort = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    assert_eq!(after_abort.generation, before_abort.generation);
    assert_eq!(after_abort.pid, before_abort.pid);
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );

    let before_malformed = runtime.snapshot().expect("host snapshot").workers()[0].generation;
    let response = request(address, "/malformed").await;
    assert!(response.starts_with("HTTP/1.1 502"));
    wait_for_worker_idle(runtime.as_ref()).await;
    assert!(runtime.snapshot().expect("host snapshot").workers()[0].generation > before_malformed);
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );

    let before_host_abort = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let failures_before_host_abort = runtime
        .snapshot()
        .expect("host snapshot")
        .background_failures();
    let response = request(address, "/posthead-host-abort").await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(!response.ends_with("0\r\n\r\n"));
    tokio::time::timeout(Duration::from_secs(10), async {
        while runtime
            .snapshot()
            .expect("host snapshot")
            .background_failures()
            == failures_before_host_abort
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("post-head cleanup failure observation");
    wait_for_worker_idle(runtime.as_ref()).await;
    let after_host_abort = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    assert!(after_host_abort.generation > before_host_abort.generation);
    assert_ne!(after_host_abort.pid, before_host_abort.pid);
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );

    let before_posthead_malformed =
        runtime.snapshot().expect("host snapshot").workers()[0].generation;
    let response = request(address, "/posthead-malformed").await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(!response.ends_with("0\r\n\r\n"));
    wait_for_worker_idle(runtime.as_ref()).await;
    assert!(
        runtime.snapshot().expect("host snapshot").workers()[0].generation
            > before_posthead_malformed
    );
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// Collects the kind of every event the host hands an adapter, and the body.
#[derive(Default)]
struct EventLog {
    kinds: Vec<&'static str>,
    body: Vec<u8>,
}

impl RuntimeAdapter<&'static str> for EventLog {
    type Payload = TestPayload;
    type Response = (Vec<&'static str>, Vec<u8>);

    fn project(&mut self, path: &'static str) -> Result<Self::Payload, RuntimeError> {
        Ok(TestPayload {
            path: path.to_string(),
        })
    }

    fn emit(&mut self, event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        self.kinds.push(match event {
            PhpResponseEvent::Head { .. } => "head",
            PhpResponseEvent::Body { bytes } => {
                self.body.extend_from_slice(bytes);
                "body"
            }
            PhpResponseEvent::Flush => "flush",
            PhpResponseEvent::ResponseEnd => "response_end",
            PhpResponseEvent::RouterDeclined => "router_declined",
            PhpResponseEvent::ResponseAbort { .. } => "response_abort",
            PhpResponseEvent::Trace { .. } => "trace",
            PhpResponseEvent::RequestDone { .. } => "request_done",
        });

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok((self.kinds, self.body))
    }
}

/// Runs one fixture request whose worker asks the host something, and returns
/// the decisions the worker was answered with, in the order it asked.
async fn host_request_decisions(
    runtime: &HostRuntime<TestInit, TestPayload>,
    path: &'static str,
) -> (Vec<&'static str>, Vec<HostDecision>) {
    let (kinds, body) = runtime
        .dispatch(path, EventLog::default())
        .await
        .expect("the host request fixture completes");

    (
        kinds,
        serde_json::from_slice(&body).expect("worker reported host decisions"),
    )
}

async fn host_request_runtime(
    config: PoolConfig,
    temp: &TempDir,
) -> (HostRuntime<TestInit, TestPayload>, PathBuf) {
    let marker = temp.path().join("pids");
    let runtime = start_runtime(
        config,
        vec![command_mode("host-request", &marker)],
        TestInit {
            application: "http",
        },
        resolver(temp),
    )
    .await
    .expect("runtime");

    (runtime, marker)
}

/// A worker that asks the host for its status is answered while it is blocked,
/// the request completes on the same worker, and no adapter sees the request.
#[tokio::test]
async fn a_host_status_request_is_answered_and_never_reaches_the_adapter() {
    let temp = TempDir::new().expect("tempdir");
    let (runtime, _marker) =
        host_request_runtime(config(1, 1, Duration::from_secs(5)), &temp).await;
    let before = runtime.snapshot().expect("host snapshot").workers()[0].clone();

    let (kinds, decisions) = host_request_decisions(&runtime, "/host-request/status").await;

    assert_eq!(
        kinds,
        ["head", "body", "response_end", "request_done"],
        "the adapter saw only the response lifecycle"
    );

    let mut workers = HostWorkerCounts::default();
    workers.leased = 1;

    assert_eq!(
        decisions,
        [HostDecision::Status(HostStatusFacts {
            phase: HostPhase::Running,
            admits_work: true,
            queued: 0,
            workers,
            background_failures: 0,
        })],
        "the asking request holds the only worker's lease"
    );

    wait_for_worker_idle(&runtime).await;
    let after = runtime.snapshot().expect("host snapshot").workers()[0].clone();

    assert_eq!(after.generation, before.generation);
    assert_eq!(after.pid, before.pid);
    runtime
        .dispatch("/follow-up", PathAdapter(Vec::new()))
        .await
        .expect("the same worker serves the next request");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// A worker asks for its own replacement. The request finishes on the worker it
/// ran on, and the pool then recycles that generation.
#[tokio::test]
async fn a_recycle_request_replaces_the_asking_worker_after_the_request_completes() {
    let temp = TempDir::new().expect("tempdir");
    let (runtime, marker) = host_request_runtime(config(1, 1, Duration::from_secs(5)), &temp).await;
    let before = runtime.snapshot().expect("host snapshot").workers()[0].clone();
    let started = std::time::Instant::now();

    let (kinds, decisions) = host_request_decisions(&runtime, "/host-request/recycle").await;

    assert_eq!(kinds, ["head", "body", "response_end", "request_done"]);
    assert_eq!(decisions, [HostDecision::Accepted]);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the reducer answered a recycle without waiting on the busy slot"
    );

    wait_for_worker_idle(&runtime).await;
    let after = runtime.snapshot().expect("host snapshot").workers()[0].clone();

    assert_eq!(after.generation.get(), before.generation.get() + 1);
    assert_ne!(after.pid, before.pid);
    assert_eq!(
        std::fs::read_to_string(&marker)
            .expect("spawn marker")
            .lines()
            .count(),
        2,
        "one replacement was spawned"
    );
    assert!(
        fact_events()
            .lock()
            .expect("fact event lock")
            .iter()
            .any(|fact| matches!(
                fact,
                HostFact::WorkerExited {
                    identity,
                    reason: Some(ripht_host::WorkerStopReason::RequestedByPhp),
                }
                    if Some(identity.pid().get()) == before.pid
            )),
        "the exit fact says that PHP asked for the replacement"
    );

    let follow_up = runtime
        .dispatch("/follow-up", PathAdapter(Vec::new()))
        .await
        .expect("the replacement serves the next request");

    assert_eq!(
        follow_up,
        format!("generation-{}:/follow-up", after.generation.get())
    );
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn slow_sse_reader_backpressures_the_worker_pipe() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(30)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let router_config =
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("request body limit"))
            .response_buffer_budget(NonZeroUsize::new(1024).expect("aggregate response budget"));
    let (address, shutdown, task) = server_with_config(Arc::clone(&runtime), router_config).await;
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(b"GET /sse-backpressure HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    let _ = read_until(&mut stream, b"data: first\n\n").await;

    wait_for_marker(&marker, "body_0").await;
    assert!(
        !marker_contains(&marker, "body_31"),
        "worker completed before unread response could apply backpressure"
    );

    let completed_without_reader = tokio::time::timeout(Duration::from_millis(100), async {
        while !marker_contains(&marker, "body_31") {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        completed_without_reader.is_err(),
        "worker bypassed HTTP backpressure"
    );
    drop(stream);
    wait_for_marker(&marker, "body_31").await;
    wait_for_worker_idle(runtime.as_ref()).await;
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

async fn request_frame_server(
    runtime: Arc<HostRuntime<TestInit, PhpRequestPayload>>,
    trusted_proxies: TrustedProxies,
) -> (
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), RuntimeError>>,
) {
    let router = host_router(
        runtime,
        || RequestFrameAdapter(Vec::new()),
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit"))
            .trusted_proxies(trusted_proxies),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("address");
    let (shutdown, signal) = oneshot::channel();
    let task = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    (address, shutdown, task)
}

/// The frame of a request, as its worker answered it, and the body after it.
fn request_frame(answer: &str) -> (PhpRequestFrame, &str) {
    let mut frames = serde_json::Deserializer::from_str(answer).into_iter();
    let frame = frames
        .next()
        .expect("request frame response")
        .expect("request frame");

    (frame, &answer[frames.byte_offset()..])
}

#[tokio::test]
async fn real_tcp_request_projects_listener_and_resolver_facts() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(1)),
            vec![command(&marker)],
            TestInit {
                application: "request-map",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) =
        request_frame_server(Arc::clone(&runtime), TrustedProxies::default()).await;

    let response = raw_request(
        address,
        "POST http://example.test:8080/users?active=1 HTTP/1.1\r\nHost: example.test:8080\r\nCookie: first=1\r\nCookie: second=2\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await;
    let (_, body) = response.split_once("\r\n\r\n").expect("HTTP response body");
    let (frame, request_body) = request_frame(body);
    let connection = frame.connection().expect("connection metadata");

    assert_eq!(frame.method(), "POST");
    assert_eq!(frame.protocol(), "HTTP/1.1");
    assert_eq!(frame.request_uri(), "/users?active=1");
    assert_eq!(frame.query_string(), "active=1");
    assert_eq!(frame.script_name(), "/index.php");
    assert_eq!(frame.path_info(), "");
    assert_eq!(request_body, "{}");
    assert!(frame.script_filename().ends_with("/public/index.php"));
    assert!(frame.document_root().ends_with("/public"));
    assert_eq!(frame.authority(), Some("example.test:8080"));
    assert_eq!(frame.target_scheme(), Some("http"));
    assert_eq!(connection.local_addr(), address);
    assert_eq!(connection.remote_addr().ip(), address.ip());
    assert_ne!(connection.remote_addr().port(), 0);
    assert!(!connection.is_tls());
    assert_eq!(
        frame
            .headers()
            .iter()
            .filter(|(name, _)| name == "cookie")
            .count(),
        2
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn a_trusted_proxys_headers_name_the_client() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let loopback = ProxyNetwork::new([127, 0, 0, 0].into(), 8).expect("proxy network");
    let trusted = TrustedProxies::new([loopback], [ForwardedHeader::For, ForwardedHeader::Proto]);

    for (proxies, client, tls) in [
        (TrustedProxies::default(), "127.0.0.1", false),
        (trusted.clone(), "203.0.113.9", true),
    ] {
        let runtime = Arc::new(
            start_runtime(
                config(1, 1, Duration::from_secs(1)),
                vec![command(&marker)],
                TestInit {
                    application: "request-map",
                },
                resolver(&temp),
            )
            .await
            .expect("runtime"),
        );
        let (address, shutdown, task) =
            request_frame_server(Arc::clone(&runtime), proxies.clone()).await;

        let response = raw_request(
            address,
            "GET /users HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-For: 198.51.100.1, 203.0.113.9\r\nX-Forwarded-Proto: https\r\nConnection: close\r\n\r\n",
        )
        .await;
        let (_, body) = response.split_once("\r\n\r\n").expect("HTTP response body");
        let (frame, _) = request_frame(body);
        let connection = frame.connection().expect("connection metadata");
        assert_eq!(connection.remote_addr().ip().to_string(), client);
        assert_eq!(connection.is_tls(), tls);

        let unreadable = raw_request(
            address,
            "GET /users HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-Proto: gopher\r\nConnection: close\r\n\r\n",
        )
        .await;
        if proxies.is_empty() {
            assert!(unreadable.starts_with("HTTP/1.1 200"), "{unreadable}");
        } else {
            assert!(unreadable.starts_with("HTTP/1.1 400"), "{unreadable}");
            assert!(unreadable.ends_with("invalid x-forwarded-proto header\n"));
        }

        shutdown.send(()).expect("server shutdown");
        task.await.expect("server task").expect("server");
        runtime
            .shutdown(ShutdownRequest::forced(Some("test".to_string())))
            .await
            .expect("runtime shutdown");
    }
}

#[tokio::test]
async fn chunked_transfer_coding_is_consumed_before_worker_projection() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(1)),
            vec![command(&marker)],
            TestInit {
                application: "transfer-coding",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) =
        request_frame_server(Arc::clone(&runtime), TrustedProxies::default()).await;

    let chunked = raw_request(
        address,
        concat!(
            "POST /chunked HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Connection: close\r\n",
            "\r\n",
            "2\r\n{}\r\n",
            "0\r\n\r\n",
        ),
    )
    .await;
    assert!(chunked.starts_with("HTTP/1.1 200"));
    let (_, body) = chunked.split_once("\r\n\r\n").expect("HTTP response body");
    let (frame, request_body) = request_frame(body);
    assert_eq!(request_body, "{}");
    assert!(
        frame
            .headers()
            .iter()
            .all(|(name, _)| name != "transfer-encoding"),
        "decoded transfer coding must not reach worker facts"
    );

    let conflicting = raw_request(
        address,
        concat!(
            "POST /conflicting HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Content-Length: 5\r\n",
            "Connection: close\r\n",
            "\r\n",
            "2\r\n{}\r\n",
            "0\r\n\r\n",
        ),
    )
    .await;
    assert!(conflicting.starts_with("HTTP/1.1 200"));
    let (_, body) = conflicting
        .split_once("\r\n\r\n")
        .expect("HTTP response body");
    let (frame, request_body) = request_frame(body);
    assert_eq!(request_body, "{}");
    assert!(
        frame
            .headers()
            .iter()
            .all(|(name, _)| name != "transfer-encoding" && name != "content-length"),
        "conflicting transport framing facts must not reach workers"
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn dynamic_request_trailers_are_rejected_before_worker_use() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(1)),
            vec![command(&marker)],
            TestInit {
                application: "trailers",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let initial = runtime.snapshot().expect("host snapshot");
    let initial_worker = &initial.workers()[0];

    let declared = raw_request(
        address,
        concat!(
            "POST /declared HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Trailer: X-Checksum\r\n",
            "Connection: close\r\n",
            "\r\n",
            "2\r\n{}\r\n",
            "0\r\n\r\n",
        ),
    )
    .await;
    assert!(declared.starts_with("HTTP/1.1 400"));
    assert!(declared.ends_with("request trailers are not supported\n"));
    assert_has_date(&declared);

    let actual = raw_request(
        address,
        concat!(
            "POST /undeclared HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Connection: close\r\n",
            "\r\n",
            "2\r\n{}\r\n",
            "0\r\n",
            "X-Checksum: undeclared\r\n",
            "\r\n",
        ),
    )
    .await;
    assert!(actual.starts_with("HTTP/1.1 400"));
    assert!(actual.ends_with("request trailers are not supported\n"));
    assert_has_date(&actual);

    let after_rejections = runtime.snapshot().expect("host snapshot");
    assert_eq!(after_rejections.queued(), 0);
    assert_eq!(
        after_rejections.workers()[0].generation,
        initial_worker.generation
    );
    assert_eq!(after_rejections.workers()[0].pid, initial_worker.pid);
    assert_eq!(
        after_rejections.workers()[0].state,
        ripht_host::WorkerState::Idle
    );
    assert_eq!(
        after_rejections.workers()[0].request_count,
        initial_worker.request_count
    );

    let follow_up = request(address, "/after-trailers").await;
    assert!(follow_up.starts_with("HTTP/1.1 200"));
    assert!(follow_up.ends_with("generation-1:/after-trailers"));
    assert_has_date(&follow_up);
    let final_status = runtime.snapshot().expect("host snapshot");
    assert_eq!(final_status.queued(), 0);
    assert_eq!(final_status.workers()[0].generation.get(), 1);
    assert_eq!(
        final_status.workers()[0].state,
        ripht_host::WorkerState::Idle
    );
    assert_eq!(final_status.workers()[0].request_count, 1);

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn production_router_serves_static_and_dynamic_requests_concurrently() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(2, 2, Duration::from_secs(10)),
            vec![
                command_mode("hold-request", &marker),
                command_mode("hold-request", &marker),
            ],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    let static_response = request(address, "/asset.txt").await;
    assert!(static_response.starts_with("HTTP/1.1 200"));
    assert!(static_response.ends_with("static-http"));
    assert_has_date(&static_response);
    let encoded = raw_request(
        address,
        "GET /asset.txt HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: identity;q=0\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(encoded.contains("content-encoding: gzip"));
    assert!(encoded.ends_with("gzip-http"));
    assert_has_date(&encoded);
    let status = request(address, "/_ripht/status").await;
    assert!(status.starts_with("HTTP/1.1 200"));
    assert!(status.contains("application/json"));
    assert!(status.contains("\"queued\":0"));
    assert!(!status.contains("RIPHT_"));
    assert_has_date(&status);
    let head_refusal = request_method(address, "HEAD", "/.env").await;
    assert!(head_refusal.starts_with("HTTP/1.1 403"));
    assert!(head_refusal.contains("content-length: 10"));
    assert!(head_refusal.ends_with("\r\n\r\n"));
    assert_has_date(&head_refusal);

    let (first, second, ()) = tokio::join!(
        request(address, "/hold"),
        request(address, "/hold"),
        async {
            wait_for_marker_count(&marker, "hold_entered", 2).await;
            std::fs::write(format!("{}.release", marker.display()), "").expect("release signal");
        }
    );
    assert!(first.starts_with("HTTP/1.1 200"));
    assert!(second.starts_with("HTTP/1.1 200"));
    assert_has_date(&first);
    assert_has_date(&second);
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers().len(),
        2
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn production_router_emits_one_redacted_access_event_per_request() {
    let prefix = unique_access_prefix("access-log");
    access_events();

    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 2, Duration::from_secs(1)),
            vec![command(&marker)],
            TestInit {
                application: "access-log",
            },
            resolver_with_access_prefix(&temp, &prefix),
        )
        .await
        .expect("runtime"),
    );
    let router_config = HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit"))
        .with_status_path(format!("{prefix}/_ripht/status"))
        .expect("status path");
    let (address, shutdown, task) = server_with_config(Arc::clone(&runtime), router_config).await;

    let static_response = request(address, &format!("{prefix}/asset.txt?token=secret")).await;
    assert!(static_response.starts_with("HTTP/1.1 200"));
    for method in ["GET", "HEAD"] {
        let status_response =
            request_method(address, method, &format!("{prefix}/_ripht/status")).await;
        assert!(status_response.starts_with("HTTP/1.1 200"));
    }
    let php_response = request(address, &format!("{prefix}/ordinary?token=secret")).await;
    assert!(php_response.starts_with("HTTP/1.1 200"));

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");

    let _completion = wait_for_completion(&prefix, |completion| {
        completion.path == format!("{prefix}/ordinary")
    })
    .await;
    let events = completion_events_for(&prefix);
    assert_eq!(events.len(), 4, "one completion event per HTTP request");
    let request_ids = events
        .iter()
        .map(|completion| completion.request_id.get())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(request_ids.len(), 4);
    for completion in &events {
        assert_eq!(completion.response_bytes == 0, completion.method == "HEAD");
        assert!(!completion.path.contains("secret"));
        assert_eq!(
            (completion.outcome, completion.client_closed),
            (ripht_host::RequestOutcome::Completed, false),
            "{completion:?}"
        );
    }
    assert!(events.iter().any(|completion| {
        completion.route == ripht_host::RequestRoute::Static
            && completion.path == format!("{prefix}/asset.txt")
    }));
    assert!(events.iter().any(|completion| {
        completion.route == ripht_host::RequestRoute::Status
            && completion.path == format!("{prefix}/_ripht/status")
    }));
    assert!(events.iter().any(|completion| {
        matches!(
            completion.route,
            ripht_host::RequestRoute::FrontController | ripht_host::RequestRoute::ScriptFile
        ) && completion.php.is_some()
    }));
}

/// A host's own status document is still served by the engine's route.
///
/// A host whose status shape is a product contract keeps that shape and gives
/// up nothing for it. The request still gets an id
/// and still lands in the access log as `status`, which is exactly what routing
/// the path itself would have cost.
#[tokio::test]
async fn a_custom_status_body_is_served_and_still_observed() {
    let prefix = unique_access_prefix("status-body");
    access_events();

    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 2, Duration::from_secs(1)),
            vec![command(&marker)],
            TestInit {
                application: "status-body",
            },
            resolver_with_access_prefix(&temp, &prefix),
        )
        .await
        .expect("runtime"),
    );
    let router_config = HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit"))
        .with_status_path(format!("{prefix}/_host/status"))
        .expect("status path")
        .status_body(|status| {
            serde_json::json!({
                "contract": 2,
                "worker_slots": status.workers().len(),
            })
        });
    let (address, shutdown, task) = server_with_config(Arc::clone(&runtime), router_config).await;

    let response = request(address, &format!("{prefix}/_host/status")).await;

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");

    assert!(response.starts_with("HTTP/1.1 200"));
    let body = response.rsplit("\r\n\r\n").next().expect("body");
    let body = serde_json::from_str::<serde_json::Value>(body).expect("json body");

    assert_eq!(
        body["contract"], 2,
        "the host's document is served, not the engine's"
    );
    assert!(
        body.get("phase").is_none(),
        "the engine's own fields are replaced, not merged: {body}"
    );

    let completion = wait_for_completion(&prefix, |completion| {
        completion.path == format!("{prefix}/_host/status")
    })
    .await;
    let events = completion_events_for(&prefix);

    assert_eq!(
        events.len(),
        1,
        "one completion event for the status request"
    );
    assert_eq!(
        completion.route,
        ripht_host::RequestRoute::Status,
        "a host-rendered body is still observed as a status route"
    );
    assert_ne!(completion.request_id.get(), 0);
}

#[tokio::test]
async fn production_router_maps_overload_and_drain_to_service_unavailable() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let oversized = vec![b'x'; 1024 * 1024 + 1];
    let rejected = request_body(address, "POST", "/oversized", &oversized).await;
    assert!(rejected.starts_with("HTTP/1.1 413"));
    assert!(rejected.ends_with("request body too large\n"));
    assert_has_date(&rejected);
    assert_eq!(runtime.snapshot().expect("host snapshot").queued(), 0);
    let malformed = raw_request(
        address,
        "POST /broken-chunk HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
    )
    .await;
    assert!(malformed.starts_with("HTTP/1.1 400"), "{malformed}");
    let overflowing = raw_request(
        address,
        "POST /huge-chunk HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\nfffffffffffffffff\r\n",
    )
    .await;
    assert!(overflowing.starts_with("HTTP/1.1 400"), "{overflowing}");
    let head_rejected = request_body(address, "HEAD", "/upload", &oversized).await;
    assert!(head_rejected.starts_with("HTTP/1.1 413"));
    assert!(head_rejected.contains("content-length: 23"));
    assert!(head_rejected.ends_with("\r\n\r\n"));
    let undeliverable = request(address, "/too-large-for-a-worker").await;
    assert!(undeliverable.starts_with("HTTP/1.1 413"), "{undeliverable}");
    let active = tokio::spawn(request(address, "/hang"));

    tokio::time::timeout(Duration::from_secs(1), async {
        while runtime.snapshot().expect("host snapshot").workers()[0].state
            != ripht_host::WorkerState::Leased
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("active request");
    let queued = tokio::spawn(request(address, "/queued"));
    tokio::time::timeout(Duration::from_secs(1), async {
        while runtime.snapshot().expect("host snapshot").queued() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued request");

    let overloaded = request(address, "/excess").await;
    assert!(overloaded.starts_with("HTTP/1.1 503"));
    assert!(overloaded.contains("content-length: 29"));
    assert_has_date(&overloaded);
    assert_eq!(runtime.snapshot().expect("host snapshot").queued(), 1);

    runtime
        .control()
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("request shutdown");
    assert_eq!(
        runtime.snapshot().expect("host snapshot").phase(),
        ripht_host::ShutdownPhase::Forced
    );
    let draining = request(address, "/after-drain").await;
    assert!(draining.starts_with("HTTP/1.1 503"));
    let head_draining = request_method(address, "HEAD", "/after-drain").await;
    assert!(head_draining.starts_with("HTTP/1.1 503"));
    assert!(head_draining.contains("content-length: 29"));
    assert!(head_draining.ends_with("\r\n\r\n"));
    runtime.control().wait_stopped().await.expect("stopped");
    let active_response = active.await.expect("active task");
    let queued_response = queued.await.expect("queued task");
    assert!(active_response.starts_with("HTTP/1.1 503"));
    assert!(queued_response.starts_with("HTTP/1.1 503"));
    let status = runtime.snapshot().expect("host snapshot");
    assert_eq!(status.phase(), ripht_host::ShutdownPhase::Stopped);
    assert_eq!(status.queued(), 0);
    assert!(status.workers().iter().all(|worker| worker.pid.is_none()));
    for path in [
        "/oversized",
        "/broken-chunk",
        "/huge-chunk",
        "/too-large-for-a-worker",
        "/excess",
        "/after-drain",
    ] {
        let refused = wait_for_completion(path, |_| true).await;
        assert_eq!(
            refused.outcome,
            ripht_host::RequestOutcome::Rejected,
            "{refused:?}"
        );
    }

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
}

#[tokio::test]
async fn production_router_distinguishes_worker_failure_and_timeout() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_millis(75)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    let timeout = request(address, "/hang").await;
    assert!(timeout.starts_with("HTTP/1.1 504"));
    assert!(timeout.ends_with("dynamic response unavailable\n"));
    assert_has_date(&timeout);

    tokio::time::timeout(Duration::from_secs(1), async {
        while runtime.snapshot().expect("host snapshot").workers()[0].state
            != ripht_host::WorkerState::Idle
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replacement worker");
    let crash = request(address, "/crash").await;
    assert!(crash.starts_with("HTTP/1.1 502"));
    assert!(crash.ends_with("dynamic response unavailable\n"));
    assert_has_date(&crash);

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// PHP ends the whole worker with `_exit(137)` once a request crosses its hard
/// memory limit. The host names that exit and replaces the worker.
#[tokio::test]
async fn a_worker_ended_by_the_php_hard_memory_limit_is_named_and_replaced() {
    let events = access_events();
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    let crashed = request(address, "/crash").await;
    assert!(crashed.starts_with("HTTP/1.1 502"), "{crashed}");
    wait_for_worker_idle(&runtime).await;
    let named = |events: &AccessEvents| {
        events.lock().expect("events").iter().any(|fields| {
            fields.get("event").map(String::as_str) == Some("worker.hard_memory_limit")
        })
    };
    assert!(
        !named(&events),
        "an ordinary crash is not named a hard memory limit"
    );

    let ended = request(address, "/hard-memory-limit").await;
    assert!(ended.starts_with("HTTP/1.1 502"), "{ended}");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !named(&events) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the exit is named");
    wait_for_worker_idle(&runtime).await;
    assert!(request(address, "/").await.starts_with("HTTP/1.1 200"));

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn dropping_blocking_dispatch_aborts_project_and_reclaims_thread() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(1)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (entered, blocker) =
        BlockingDispatch::start(Arc::clone(&runtime), "/dropped-reservation-blocker");
    entered.await.expect("blocker reserved capacity");

    drop(blocker);

    let response = runtime
        .dispatch("/after-blocker-drop", PathAdapter(Vec::new()))
        .await
        .expect("capacity restored after blocker drop");
    assert_eq!(response, "generation-1:/after-blocker-drop");
    let status = runtime.snapshot().expect("host snapshot");
    assert_eq!(status.queued(), 0);
    assert_eq!(status.workers()[0].generation.get(), 1);
    assert_eq!(status.workers()[0].state, ripht_host::WorkerState::Idle);
    assert_eq!(status.workers()[0].request_count, 1);
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn blocking_dispatch_timeout_cancels_async_dispatch_before_join() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (entered, mut blocker) = BlockingDispatch::start(Arc::clone(&runtime), "/hang");
    entered.await.expect("blocker reserved capacity");
    blocker.continue_project();
    tokio::time::timeout(Duration::from_secs(1), async {
        while runtime.snapshot().expect("host snapshot").workers()[0].state
            != ripht_host::WorkerState::Leased
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("blocking dispatch leased worker");

    let error = blocker
        .wait(Duration::ZERO)
        .await
        .expect_err("blocking dispatch wait must time out");
    assert_eq!(error, BlockingDispatchError::TimedOut);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = runtime.snapshot().expect("host snapshot");
            let worker = &snapshot.workers()[0];
            if worker.generation.get() == 2 && worker.state == ripht_host::WorkerState::Idle {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("canceled blocker replacement");

    let response = runtime
        .dispatch("/after-blocker-cancel", PathAdapter(Vec::new()))
        .await
        .expect("capacity restored after blocker cancellation");
    assert_eq!(response, "generation-2:/after-blocker-cancel");
    let status = runtime.snapshot().expect("host snapshot");
    assert_eq!(status.queued(), 0);
    assert_eq!(status.workers()[0].generation.get(), 2);
    assert_eq!(status.workers()[0].state, ripht_host::WorkerState::Idle);
    assert_eq!(status.workers()[0].request_count, 1);
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn production_router_maps_unavailable_worker_to_service_unavailable() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(1)),
            vec![command_mode("hang-replacement", &marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    let crash = request(address, "/crash").await;
    assert!(crash.starts_with("HTTP/1.1 502"));
    tokio::time::timeout(Duration::from_secs(10), async {
        while runtime.snapshot().expect("host snapshot").workers()[0].state
            != ripht_host::WorkerState::Retrying
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed replacement");
    let unavailable = request(address, "/after-failure").await;

    assert!(unavailable.starts_with("HTTP/1.1 503"));
    assert!(unavailable.ends_with("dynamic response unavailable\n"));
    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

fn held_config(limits: ripht_host::HeldStreams) -> HostRouterConfig {
    HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit")).held_streams(limits)
}

async fn held_runtime(marker: &Path, temp: &TempDir) -> Arc<HostRuntime<TestInit, TestPayload>> {
    Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(marker)],
            TestInit {
                application: "http",
            },
            resolver(temp),
        )
        .await
        .expect("runtime"),
    )
}

async fn open_held(address: std::net::SocketAddr, path: &str) -> tokio::net::TcpStream {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");

    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .expect("request");

    stream
}

async fn wait_for_held<I, P>(runtime: &HostRuntime<I, P>, held: usize)
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.snapshot().expect("host snapshot").held_streams() != held {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("held stream count");
}

/// The worker is idle and serves again while the client stays connected, the
/// grant never reaches the client, and closing the channel ends the response.
#[tokio::test]
async fn a_held_stream_frees_its_worker_and_carries_published_events() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = held_runtime(&marker, &temp).await;
    let limits = ripht_host::HeldStreams::default()
        .queue(NonZeroU32::new(3).expect("three"))
        .expect("a queue of three");
    let (address, shutdown, task) =
        server_with_config(Arc::clone(&runtime), held_config(limits)).await;
    let pid = runtime.snapshot().expect("host snapshot").workers()[0].pid;
    let mut stream = open_held(address, "/held/orders-7").await;
    let head = read_until(&mut stream, b"retry: 3000\n\n").await;

    assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"));
    assert!(
        !String::from_utf8_lossy(&head)
            .to_ascii_lowercase()
            .contains("ripht-stream")
    );
    wait_for_worker_idle(runtime.as_ref()).await;
    wait_for_held(runtime.as_ref(), 1).await;
    assert!(
        request(address, "/follow-up")
            .await
            .starts_with("HTTP/1.1 200")
    );
    assert_eq!(
        runtime.snapshot().expect("host snapshot").workers()[0].pid,
        pid
    );

    let message = ripht_host::StreamMessage::new("19.99").event("paid");

    assert_eq!(runtime.streams().publish("orders-7", message), Ok(1));
    read_until(&mut stream, b"event: paid\ndata: 19.99\n\n").await;

    runtime.streams().close("orders-7");
    read_until(&mut stream, b"0\r\n\r\n").await;
    wait_for_held(runtime.as_ref(), 0).await;

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// A server without held streams warns once about the first valid grant it
/// drops, each server for itself; a malformed grant doesn't use up the warning,
/// and a server with held streams never logs it.
#[tokio::test]
async fn a_server_without_held_streams_warns_once_about_a_grant() {
    let events = access_events();
    let warnings = || {
        events
            .lock()
            .expect("access capture lock")
            .iter()
            .filter(|event| {
                event.get("event").map(String::as_str) == Some("stream.grant_refused")
                    && event.get("reason").map(String::as_str)
                        == Some("held streams are off; set held_streams on the server")
            })
            .count()
    };
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = held_runtime(&marker, &temp).await;
    let off = || HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit"));
    let before = warnings();

    let (first, first_shutdown, first_task) = server_with_config(Arc::clone(&runtime), off()).await;
    assert!(
        request(first, "/held/orders*7")
            .await
            .starts_with("HTTP/1.1 200")
    );
    assert_eq!(warnings(), before);
    for _ in 0..2 {
        let response = request(first, "/held/orders-7").await;

        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("retry: 3000"), "{response}");
        assert!(
            !response.to_ascii_lowercase().contains("ripht-stream"),
            "{response}"
        );
    }
    assert_eq!(warnings(), before + 1);
    assert_eq!(
        runtime
            .streams()
            .publish("orders-7", ripht_host::StreamMessage::new("19.99")),
        Ok(0)
    );

    let (second, second_shutdown, second_task) =
        server_with_config(Arc::clone(&runtime), off()).await;
    assert!(
        request(second, "/held/orders-7")
            .await
            .starts_with("HTTP/1.1 200")
    );
    assert_eq!(warnings(), before + 2);

    let (held, held_shutdown, held_task) = server_with_config(
        Arc::clone(&runtime),
        held_config(ripht_host::HeldStreams::default()),
    )
    .await;
    let mut stream = open_held(held, "/held/orders-8").await;
    read_until(&mut stream, b"retry: 3000\n\n").await;
    wait_for_held(runtime.as_ref(), 1).await;
    runtime.streams().close("orders-8");
    read_until(&mut stream, b"0\r\n\r\n").await;
    wait_for_held(runtime.as_ref(), 0).await;
    assert_eq!(warnings(), before + 2);

    for (shutdown, task) in [
        (first_shutdown, first_task),
        (second_shutdown, second_task),
        (held_shutdown, held_task),
    ] {
        shutdown.send(()).expect("server shutdown");
        task.await.expect("server task").expect("server");
    }
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// Shutdown is acknowledged with hub admission already closed, so a head that
/// arrives right after holds nothing and ends after PHP's body.
#[tokio::test]
async fn a_head_after_shutdown_is_requested_holds_nothing() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = held_runtime(&marker, &temp).await;
    let (address, shutdown, task) = server_with_config(
        Arc::clone(&runtime),
        held_config(ripht_host::HeldStreams::default()),
    )
    .await;
    let mut held = open_held(address, "/held/early").await;

    read_until(&mut held, b"retry: 3000\n\n").await;
    wait_for_held(runtime.as_ref(), 1).await;

    let late = tokio::spawn(request(address, "/held-wait/late"));

    wait_for_marker(&marker, "held_head").await;
    runtime
        .control()
        .request_shutdown(
            ShutdownRequest::graceful()
                .drain(Duration::from_secs(5))
                .deadline(Duration::from_secs(10))
                .build()
                .expect("graceful request"),
        )
        .await
        .expect("shutdown requested");
    read_until(&mut held, b"0\r\n\r\n").await;
    signal_marker(&marker, "release");

    let late = tokio::time::timeout(Duration::from_secs(5), late)
        .await
        .expect("the late response ends after PHP's body")
        .expect("request task");

    assert!(late.contains("retry: 3000"), "{late}");
    assert_eq!(
        runtime
            .streams()
            .publish("late", ripht_host::StreamMessage::new("x")),
        Ok(0)
    );

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime.control().wait_stopped().await.expect("drained");
}

/// A server that closes a connection whose writes stall for `timeout`,
/// sending through a [`HELD_SOCKET_BUFFER`] kernel buffer.
async fn write_timeout_server<F, A>(
    temp: &TempDir,
    application: &'static str,
    adapter: F,
    router: HostRouterConfig,
    timeout: Duration,
) -> ripht_host::RunningServer
where
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Payload: Serialize + Send + Sync + 'static,
    A::Response: Send + 'static,
{
    let socket = tokio::net::TcpSocket::new_v4().expect("listener socket");

    socket
        .set_send_buffer_size(HELD_SOCKET_BUFFER)
        .expect("pin the send buffer");
    socket
        .bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("bind the listener");

    ServerBuilder::unbound(
        config(1, 8, Duration::from_secs(5)),
        vec![command(&temp.path().join("pids"))],
        TestInit { application },
        resolver(temp),
        adapter,
        router,
    )
    .listener(socket.listen(1024).expect("listen"))
    .write_timeout(timeout)
    .start()
    .await
    .expect("server")
}

fn text_adapter() -> TextAdapter {
    TextAdapter {
        body: Vec::new(),
        fail_request_done: false,
        fail_finish: false,
    }
}

/// Held-stream limits that only a write timeout can end: one stream at a
/// time, and a queue no test publish outgrows.
fn one_patient_stream() -> HostRouterConfig {
    held_config(
        ripht_host::HeldStreams::default()
            .max_streams(NonZeroUsize::new(1).expect("one"))
            .queue(NonZeroU32::new(65_536).expect("queue"))
            .expect("the largest queue"),
    )
}

/// Publishes `count` messages of 60 KiB, each reaching one stream.
fn flood(server: &ripht_host::RunningServer, channel: &str, count: usize) {
    let message = ripht_host::StreamMessage::new(vec![b'x'; 60 * 1024]);

    for _ in 0..count {
        assert_eq!(server.streams().publish(channel, message.clone()), Ok(1));
    }
}

fn write_timeouts(events: &AccessEvents, peer: std::net::SocketAddr) -> usize {
    events
        .lock()
        .expect("access capture lock")
        .iter()
        .filter(|event| {
            event.get("event").map(String::as_str) == Some("connection.write_timeout")
                && event.get("peer") == Some(&peer.to_string())
        })
        .count()
}

async fn wait_for_server_held(server: &ripht_host::RunningServer, held: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while server
            .control()
            .snapshot()
            .expect("snapshot")
            .held_streams()
            != held
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("held stream count");
}

/// Sends `path` on a kept-alive connection and returns the response body.
async fn keep_alive_request(stream: &mut tokio::net::TcpStream, path: &str) -> String {
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .expect("request");
    let (head, mut body) = read_head(stream).await;
    assert!(head.starts_with("http/1.1 200"), "{head}");
    let received = body.len();
    body.resize(content_length(&head).expect("content length"), 0);
    stream
        .read_exact(&mut body[received..])
        .await
        .expect("response body");

    String::from_utf8(body).expect("body text")
}

/// The next response's status line and headers in lower case, and the bytes
/// received after them.
async fn read_head(stream: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut head = read_until(stream, b"\r\n\r\n").await;
    let end = head
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("head end")
        + 4;
    let rest = head.split_off(end);

    (String::from_utf8_lossy(&head).to_lowercase(), rest)
}

fn content_length(head: &str) -> Option<usize> {
    head.lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map(|length| length.parse().expect("numeric content length"))
}

/// The next request on the connection is answered by the bytes right after the
/// first response, so a response that sends a body it may not, or a length
/// that isn't its own, fails here.
#[tokio::test]
async fn every_response_leaves_its_connection_ready_for_the_next_request() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    for (method, path, status, length) in [
        ("HEAD", "/ordinary", 201, Some(8)),
        ("HEAD", "/undeclared-length", 200, None),
        ("HEAD", "/asset.txt", 200, Some(11)),
        ("HEAD", "/status-204", 204, None),
        ("GET", "/status-204", 204, None),
        ("GET", "/status-205", 205, Some(0)),
        ("GET", "/status-304", 304, None),
        ("GET", "/sse-204-flush", 204, None),
    ] {
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream
            .write_all(format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .expect("request");
        let (head, rest) = read_head(&mut stream).await;

        assert!(
            head.starts_with(&format!("http/1.1 {status}")),
            "{path}: {head}"
        );
        assert_eq!(content_length(&head), length, "{method} {path}: {head}");
        assert!(!head.contains("transfer-encoding"), "{path}: {head}");
        assert!(rest.is_empty(), "{path}: {rest:?}");
        wait_for_worker_idle(runtime.as_ref()).await;
        assert!(
            keep_alive_request(&mut stream, "/follow-up")
                .await
                .ends_with(":/follow-up"),
            "{method} {path}"
        );
        wait_for_worker_idle(runtime.as_ref()).await;
    }

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// The whole body is taken off the connection, read by PHP or not, so the next
/// request starts right after it.
#[tokio::test]
async fn every_request_body_leaves_its_connection_ready_for_the_next_request() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let limit = 1024 * 1024;

    for (path, fields, body, status) in [
        ("/upload", "Content-Length: 5", vec![b'x'; 5], 200),
        (
            "/upload",
            "Content-Length: 300000",
            vec![b'x'; 300_000],
            200,
        ),
        (
            "/upload",
            "Transfer-Encoding: chunked",
            b"5\r\nhello\r\n0\r\n\r\n".to_vec(),
            200,
        ),
        (
            "/upload",
            "Expect: 100-continue\r\nContent-Length: 5",
            vec![b'x'; 5],
            200,
        ),
        (
            "/upload",
            "Expect: 100-continue\r\nTransfer-Encoding: chunked",
            b"5\r\nhello\r\n0\r\n\r\n".to_vec(),
            200,
        ),
        // Refused by its length, and answered while the client still sends.
        (
            "/upload",
            "Content-Length: 4194304",
            vec![b'x'; 4 * limit],
            413,
        ),
        // No PHP script reads these.
        ("/asset.txt", "Content-Length: 5", vec![b'x'; 5], 405),
        (
            "/asset.txt",
            "Content-Length: 4194304",
            vec![b'x'; 4 * limit],
            405,
        ),
        (
            "/_ripht/status",
            "Content-Length: 4194304",
            vec![b'x'; 4 * limit],
            405,
        ),
    ] {
        let case = format!("{path} {fields}");
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        stream
            .write_all(
                format!("POST {path} HTTP/1.1\r\nHost: localhost\r\n{fields}\r\n\r\n").as_bytes(),
            )
            .await
            .expect("request");
        if fields.starts_with("Expect") {
            let (head, rest) = read_head(&mut stream).await;
            assert_eq!(head, "http/1.1 100 continue\r\n\r\n", "{case}");
            assert!(rest.is_empty(), "{case}");
        }
        stream.write_all(&body).await.expect("request body");
        let (head, mut received) = read_head(&mut stream).await;

        assert!(
            head.starts_with(&format!("http/1.1 {status}")),
            "{case}: {head}"
        );
        let length = content_length(&head).expect("content length");
        while received.len() < length {
            assert_ne!(
                stream.read_buf(&mut received).await.expect("response body"),
                0
            );
        }
        wait_for_worker_idle(runtime.as_ref()).await;
        assert!(
            keep_alive_request(&mut stream, "/follow-up")
                .await
                .ends_with(":/follow-up"),
            "{case}"
        );
        wait_for_worker_idle(runtime.as_ref()).await;
    }
    wait_for_completion("/_ripht/status", |completion| {
        completion.status_code == 405
            && completion.route == ripht_host::RequestRoute::MethodNotAllowed
    })
    .await;

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// A request that expects `100 Continue` is refused before its body is sent.
/// The connection closes, since a body that may never come would be mistaken
/// for the next request.
#[tokio::test]
async fn an_expected_body_nothing_reads_is_refused_unsent() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;

    for (path, length, status) in [
        ("/upload", 4 * 1024 * 1024, 413),
        ("/asset.txt", 5, 405),
        ("/_ripht/status", 5, 405),
    ] {
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: {length}\r\n\r\n"
        );
        let response = tokio::time::timeout(Duration::from_secs(5), raw_request(address, &request))
            .await
            .expect("the connection closes after the refusal");

        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{path}: {response}"
        );
        assert!(
            response.contains("\r\nconnection: close\r\n"),
            "{path}: {response}"
        );
    }

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn a_client_that_leaves_frees_its_bytes_while_its_script_runs_on() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(2, 2, Duration::from_secs(30)),
            vec![command(&marker), command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let upload = NonZeroUsize::new(1024).expect("body limit");
    let (address, shutdown, task) = server_with_config(
        Arc::clone(&runtime),
        HostRouterConfig::new(upload)
            .request_body_budget(upload)
            .response_buffer_budget(NonZeroUsize::new(b"ordinary".len()).expect("budget")),
    )
    .await;
    let answered = async |status: u16| {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !request_body(address, "POST", "/ordinary", &[b'x'; 1024])
                .await
                .starts_with(&format!("HTTP/1.1 {status}"))
            {}
        })
        .await
        .unwrap_or_else(|_| panic!("no request was answered {status}"));
    };
    let states = || {
        let snapshot = runtime.snapshot().expect("host snapshot");
        snapshot
            .workers()
            .iter()
            .map(|worker| (worker.state, worker.generation.get()))
            .collect::<Vec<_>>()
    };

    let mut client = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    client
        .write_all(
            b"POST /ordinary-barrier HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1024\r\n\r\n",
        )
        .await
        .expect("request");
    client.write_all(&[b'x'; 1024]).await.expect("request body");
    wait_for_marker(&marker, "ordinary_body").await;
    answered(503).await;

    drop(client);
    answered(201).await;
    assert!(
        states().contains(&(ripht_host::WorkerState::Leased, 1)),
        "{:?}",
        states()
    );
    signal_marker(&marker, "ordinary_end");
    tokio::time::timeout(Duration::from_secs(10), async {
        while states() != [(ripht_host::WorkerState::Idle, 1); 2] {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the script did not end: {:?}", states()));

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// However an upload ends, the bytes it held are free for the next one.
#[tokio::test]
async fn uploads_share_a_byte_budget() {
    access_events();
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let limit = NonZeroUsize::new(1024).expect("body limit");
    let (address, shutdown, task) = server_with_config(
        Arc::clone(&runtime),
        HostRouterConfig::new(limit)
            .request_body_budget(limit)
            .request_body_timeout(Duration::from_secs(2)),
    )
    .await;
    let small_upload = async |status: u16| {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let response = raw_request(
                    address,
                    "POST /small-upload HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 2\r\n\r\nab",
                )
                .await;
                if response.starts_with(&format!("HTTP/1.1 {status}")) {
                    break response;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no upload was answered {status}"))
    };

    // An upload in the queue still holds its bytes.
    let active = tokio::spawn(request(address, "/ordinary-barrier"));
    wait_for_marker(&marker, "ordinary_body").await;
    let queued =
        tokio::spawn(async move { request_body(address, "POST", "/upload", &[b'x'; 1024]).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.snapshot().expect("host snapshot").queued() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued upload");
    let refused = raw_request(
        address,
        "POST /small-upload HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 2\r\n\r\nab",
    )
    .await;
    assert!(
        refused.ends_with("server busy reading request bodies\n"),
        "{refused}"
    );
    signal_marker(&marker, "ordinary_end");
    for response in [active, queued] {
        let response = response.await.expect("request task");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    for ending in ["finished", "abandoned", "stalled"] {
        let mut large = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        large
            .write_all(b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1024\r\n\r\n")
            .await
            .expect("request");
        large.write_all(&[b'x'; 1023]).await.expect("request body");

        let refused = small_upload(503).await;
        assert!(refused.to_lowercase().contains("\r\nretry-after: 5\r\n"));
        assert!(refused.ends_with("server busy reading request bodies\n"));

        match ending {
            "finished" => {
                large.write_all(b"x").await.expect("last byte");
                let (head, _) = read_head(&mut large).await;
                assert!(head.starts_with("http/1.1 200"), "{head}");
            }
            "abandoned" => drop(large),
            _ => {
                let mut response = String::new();
                tokio::time::timeout(Duration::from_secs(5), large.read_to_string(&mut response))
                    .await
                    .expect("a stalled upload times out")
                    .expect("timeout response");
                assert!(response.starts_with("HTTP/1.1 408"), "{response}");
                assert!(response.contains("\r\nconnection: close\r\n"), "{response}");
                assert!(response.ends_with("request body timed out\n"));
            }
        }
        small_upload(200).await;
    }
    wait_for_completion("/small-upload", |completion| {
        completion.path == "/small-upload"
            && completion.status_code == 503
            && completion.outcome == ripht_host::RequestOutcome::RequestBodyBudgetExhausted
    })
    .await;

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn requests_their_clients_abandon_are_logged_as_client_closed() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let connect = async || {
        tokio::net::TcpStream::connect(address)
            .await
            .expect("connect")
    };

    for (body, framing, sent) in [
        ("declared", "Content-Length: 5000", "abc"),
        ("chunked", "Transfer-Encoding: chunked", "3\r\nabc\r\n"),
        ("mid-chunk", "Transfer-Encoding: chunked", "9\r\nabc"),
    ] {
        for ending in ["closed", "reset"] {
            let mut stream = connect().await;
            stream
                .write_all(
                    format!("POST /abandoned-{body}-{ending} HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\n{framing}\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .expect("request");
            read_until(&mut stream, b"100 Continue\r\n\r\n").await;
            stream.write_all(sent.as_bytes()).await.expect("body");
            if ending == "reset" {
                stream.set_zero_linger().expect("reset on close");
            }
            drop(stream);
        }
    }

    let (mut client, connection) = h2::client::handshake(connect().await)
        .await
        .expect("HTTP/2 handshake");
    let connection = tokio::spawn(connection);
    let (_response, mut upload) = client
        .send_request(
            axum::http::Request::post("http://localhost/abandoned-h2-reset")
                .body(())
                .expect("request"),
            false,
        )
        .expect("send request");
    upload
        .send_data(axum::body::Bytes::from_static(b"abc"), false)
        .expect("send data");
    // Its answer comes after the server has the upload's first bytes.
    let (next, _) = client
        .send_request(
            axum::http::Request::get("http://localhost/_ripht/status")
                .body(())
                .expect("request"),
            true,
        )
        .expect("send request");
    next.await.expect("next answer");
    upload.send_reset(h2::Reason::CANCEL);

    for path in [
        "/abandoned-declared-closed",
        "/abandoned-declared-reset",
        "/abandoned-chunked-closed",
        "/abandoned-chunked-reset",
        "/abandoned-mid-chunk-closed",
        "/abandoned-mid-chunk-reset",
        "/abandoned-h2-reset",
    ] {
        let abandoned = wait_for_completion(path, |_| true).await;
        assert_eq!(
            (abandoned.outcome, abandoned.client_closed),
            (ripht_host::RequestOutcome::ClientClosed, true),
            "{abandoned:?}"
        );
    }

    let mut waiting = connect().await;
    waiting
        .write_all(b"GET /ordinary-barrier HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    wait_for_marker(&marker, "ordinary_body").await;
    drop(waiting);
    signal_marker(&marker, "ordinary_end");
    let abandoned = wait_for_completion("/ordinary-barrier", |_| true).await;
    assert_eq!(
        (
            abandoned.status_code,
            abandoned.outcome,
            abandoned.client_closed
        ),
        (499, ripht_host::RequestOutcome::ClientClosed, true),
        "{abandoned:?}"
    );

    drop(client);
    connection.abort();
    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// Each script gets the whole request timeout, however long its body took.
#[tokio::test]
async fn unfinished_uploads_leave_the_queue_and_the_request_timeout_alone() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let request_timeout = Duration::from_millis(500);
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, request_timeout),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let mut uploads = Vec::new();
    for _ in 0..4 {
        let mut upload = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect");
        upload
            .write_all(b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\na")
            .await
            .expect("half an upload");
        uploads.push(upload);
    }

    tokio::time::sleep(request_timeout / 2).await;
    let response = request(address, "/meanwhile").await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    tokio::time::sleep(request_timeout).await;

    for mut upload in uploads {
        wait_for_worker_idle(runtime.as_ref()).await;
        upload.write_all(b"b").await.expect("the other half");
        let (head, _) = read_head(&mut upload).await;
        assert!(head.starts_with("http/1.1 200"), "{head}");
    }

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// The connection belongs to the server, so a script can't close it or
/// describe it.
#[tokio::test]
async fn a_scripts_connection_headers_are_not_sent() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        start_runtime(
            config(1, 1, Duration::from_secs(5)),
            vec![command(&marker)],
            TestInit {
                application: "http",
            },
            resolver(&temp),
        )
        .await
        .expect("runtime"),
    );
    let (address, shutdown, task) = server(Arc::clone(&runtime)).await;
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");

    stream
        .write_all(b"GET /connection-headers HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    let (head, mut body) = read_head(&mut stream).await;
    let received = body.len();
    body.resize(content_length(&head).expect("content length"), 0);
    stream
        .read_exact(&mut body[received..])
        .await
        .expect("response body");

    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("x-name: café"), "{head}");
    for dropped in [
        "\nconnection:",
        "keep-alive",
        "proxy-connection",
        "\nte:",
        "trailer",
        "upgrade",
    ] {
        assert!(!head.contains(dropped), "{dropped}: {head}");
    }
    wait_for_worker_idle(runtime.as_ref()).await;
    keep_alive_request(&mut stream, "/follow-up").await;

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

/// The stalled client holds its stream's permit only until the timeout: the
/// slot frees and a replacement is granted while the stalled socket is still
/// unread, and the stalled client then sees the connection end.
#[tokio::test]
async fn a_stalled_reader_is_closed_after_the_write_timeout() {
    let events = access_events();
    let temp = TempDir::new().expect("tempdir");
    let server = write_timeout_server(
        &temp,
        "http",
        text_adapter,
        one_patient_stream(),
        Duration::from_secs(1),
    )
    .await;
    let address = server.local_address();
    let mut stalled = held_connection(address).await;
    let peer = stalled.local_addr().expect("client address");

    stalled
        .write_all(b"GET /held/stalled HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    read_until(&mut stalled, b"retry: 3000\n\n").await;
    wait_for_server_held(&server, 1).await;
    flood(&server, "stalled", 64);

    tokio::time::timeout(Duration::from_secs(10), async {
        while write_timeouts(&events, peer) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stalled connection timed out");
    wait_for_server_held(&server, 0).await;
    let mut replacement = open_held(address, "/held/replacement").await;
    read_until(&mut replacement, b"retry: 3000\n\n").await;
    wait_for_server_held(&server, 1).await;

    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        let mut chunk = vec![0_u8; 64 * 1024];
        loop {
            match stalled.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "the stalled connection stayed open");
    assert_eq!(write_timeouts(&events, peer), 1);

    server.streams().close("replacement");
    read_until(&mut replacement, b"0\r\n\r\n").await;
    server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("server shutdown");
}

/// A client that reads slowly keeps every write completing, so a response
/// that takes longer than the timeout to deliver is never cut off.
#[tokio::test]
async fn a_slow_reader_is_not_closed() {
    let events = access_events();
    let temp = TempDir::new().expect("tempdir");
    let server = write_timeout_server(
        &temp,
        "http",
        text_adapter,
        one_patient_stream(),
        Duration::from_secs(5),
    )
    .await;
    let mut slow = held_connection(server.local_address()).await;
    let peer = slow.local_addr().expect("client address");

    slow.write_all(b"GET /held/slow HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    read_until(&mut slow, b"retry: 3000\n\n").await;
    wait_for_server_held(&server, 1).await;
    flood(&server, "slow", 64);

    let started = tokio::time::Instant::now();
    let mut received = 0;
    let mut chunk = vec![0_u8; 8 * 1024];
    while received < 64 * 60 * 1024 {
        let read = slow.read(&mut chunk).await.expect("slow read");
        assert_ne!(read, 0, "the slow connection ended after {received} bytes");
        received += read;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(started.elapsed() > Duration::from_secs(2));
    assert_eq!(write_timeouts(&events, peer), 0);
    assert_eq!(
        server
            .control()
            .snapshot()
            .expect("snapshot")
            .held_streams(),
        1
    );
    server.streams().close("slow");
    read_until(&mut slow, b"0\r\n\r\n").await;
    server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("server shutdown");
}

/// An idle kept-alive connection outlives the timeout, and the requests on it
/// carry the connection's addresses through the wrapped transport.
#[tokio::test]
async fn an_idle_connection_is_not_closed() {
    let events = access_events();
    let temp = TempDir::new().expect("tempdir");
    let server = write_timeout_server(
        &temp,
        "request-map",
        || RequestFrameAdapter(Vec::new()),
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit")),
        Duration::from_secs(1),
    )
    .await;
    let address = server.local_address();
    let mut idle = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    let peer = idle.local_addr().expect("client address");

    for _ in 0..2 {
        let body = keep_alive_request(&mut idle, "/users").await;
        let frame: PhpRequestFrame = serde_json::from_str(&body).expect("request frame");
        let connection = frame.connection().expect("connection metadata");

        assert_eq!(connection.local_addr(), address);
        assert_eq!(connection.remote_addr(), peer);
        assert!(!connection.is_tls());
        tokio::time::sleep(Duration::from_secs(3)).await;
    }

    assert_eq!(write_timeouts(&events, peer), 0);
    server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("server shutdown");
}

/// A client transport whose reads stop while `paused` is set.
struct PausableRead {
    stream: tokio::net::TcpStream,
    paused: Arc<std::sync::atomic::AtomicBool>,
}

impl tokio::io::AsyncRead for PausableRead {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.paused.load(Ordering::Relaxed) {
            return std::task::Poll::Pending;
        }
        std::pin::Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for PausableRead {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// An HTTP/2 client that stops reading its socket is closed with its streams.
#[tokio::test]
async fn a_stalled_http2_connection_is_closed() {
    let events = access_events();
    let temp = TempDir::new().expect("tempdir");
    let server = write_timeout_server(
        &temp,
        "http",
        text_adapter,
        one_patient_stream(),
        Duration::from_secs(1),
    )
    .await;
    let stream = held_connection(server.local_address()).await;
    let peer = stream.local_addr().expect("client address");
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (mut client, connection) = h2::client::Builder::new()
        .initial_window_size(16 * 1024 * 1024)
        .initial_connection_window_size(16 * 1024 * 1024)
        .handshake::<_, axum::body::Bytes>(PausableRead {
            stream,
            paused: Arc::clone(&paused),
        })
        .await
        .expect("HTTP/2 handshake");
    let connection = tokio::spawn(connection);
    let (response, _) = client
        .send_request(
            axum::http::Request::get("http://localhost/held/stalled-h2")
                .body(())
                .expect("request"),
            true,
        )
        .expect("send request");
    let response = response.await.expect("response head");

    assert_eq!(response.status(), axum::http::StatusCode::OK);
    wait_for_server_held(&server, 1).await;
    paused.store(true, Ordering::Relaxed);
    flood(&server, "stalled-h2", 64);
    tokio::time::timeout(Duration::from_secs(10), async {
        while write_timeouts(&events, peer) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stalled HTTP/2 connection timed out");
    wait_for_server_held(&server, 0).await;

    connection.abort();
    server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("server shutdown");
}

/// One HTTP/2 stream stalled on its own flow-control window leaves the
/// connection's transport writing for the other streams, so the connection
/// stays open past the timeout.
#[tokio::test]
async fn an_isolated_http2_stream_stall_is_not_closed() {
    let events = access_events();
    let temp = TempDir::new().expect("tempdir");
    let server = write_timeout_server(
        &temp,
        "http",
        text_adapter,
        one_patient_stream(),
        Duration::from_secs(1),
    )
    .await;
    let stream = tokio::net::TcpStream::connect(server.local_address())
        .await
        .expect("connect");
    let peer = stream.local_addr().expect("client address");
    let (mut client, connection) = h2::client::Builder::new()
        .initial_window_size(16 * 1024)
        .initial_connection_window_size(16 * 1024 * 1024)
        .handshake::<_, axum::body::Bytes>(stream)
        .await
        .expect("HTTP/2 handshake");
    let connection = tokio::spawn(connection);
    let (stalled, _) = client
        .send_request(
            axum::http::Request::get("http://localhost/held/isolated")
                .body(())
                .expect("request"),
            true,
        )
        .expect("send request");
    let stalled = stalled.await.expect("held response head");

    assert_eq!(stalled.status(), axum::http::StatusCode::OK);
    wait_for_server_held(&server, 1).await;
    flood(&server, "isolated", 16);
    for _ in 0..3 {
        let (response, _) = client
            .send_request(
                axum::http::Request::get("http://localhost/follow-up")
                    .body(())
                    .expect("request"),
                true,
            )
            .expect("send request");
        let response = response.await.expect("follow-up response");
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let mut body = response.into_body();
        while let Some(chunk) = body.data().await {
            let chunk = chunk.expect("follow-up body");
            body.flow_control()
                .release_capacity(chunk.len())
                .expect("release capacity");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    assert_eq!(write_timeouts(&events, peer), 0);
    assert_eq!(
        server
            .control()
            .snapshot()
            .expect("snapshot")
            .held_streams(),
        1
    );
    drop(stalled);
    connection.abort();
    server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("server shutdown");
}
