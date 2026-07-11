#![cfg(unix)]

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ripht_server::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpRequestFrame, PoolConfig, ResolverConfig,
    RestartPolicy, RuntimeAdapter, RuntimeError, ServeResolver, ShutdownRequest, WorkerCommand,
    WorkerCount, WorkerResponseFrame, host_router, serve_router,
};
use serde::Serialize;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

#[derive(Clone, Serialize)]
struct TestInit {
    application: &'static str,
}

#[derive(Serialize)]
struct TestPayload {
    path: String,
}

struct TextAdapter(Vec<u8>);

struct RequestFrameAdapter(Vec<u8>);

impl RuntimeAdapter<DynamicRequest> for RequestFrameAdapter {
    type Payload = PhpRequestFrame;
    type Response = String;

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        PhpRequestFrame::try_from_dynamic(request).map_err(Into::into)
    }

    fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        if let WorkerResponseFrame::Body { bytes, .. } = frame {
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
        Ok(TestPayload { path: request.path })
    }

    fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        if let WorkerResponseFrame::Body { bytes, .. } = frame {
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
            Ok(ProjectControl::Abort) | Err(_) => Err(RuntimeError::RequestCancelled),
        }
    }

    fn emit(&mut self, _frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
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
        let (cancel, cancelled) = oneshot::channel();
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
                    _ = cancelled => Err(RuntimeError::RequestCancelled),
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
                        self.result.take();
                        self.join_thread()?;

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

    fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        if let WorkerResponseFrame::Body { bytes, .. } = frame {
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
    WorkerCommand::new(PathBuf::from(env!("CARGO_BIN_EXE_ripht-server-smoke")))
        .expect("command")
        .arg("--worker")
        .arg(mode)
        .arg(marker.to_string_lossy())
}

fn config(workers: u32, queue: u32, timeout: Duration) -> PoolConfig {
    PoolConfig::new(
        WorkerCount::Fixed(NonZeroU32::new(workers).expect("workers")),
        NonZeroU32::new(queue).expect("queue"),
        NonZeroU32::new(100).expect("requests"),
        timeout,
        Duration::from_secs(1),
        Duration::from_millis(50),
        RestartPolicy::OnCrash,
    )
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

struct SlowBodyRequest {
    method: &'static str,
    path: &'static str,
    content_length: usize,
    first_chunk: &'static [u8],
    pause: Duration,
    rest: &'static [u8],
}

async fn slow_body_request(
    address: std::net::SocketAddr,
    request: SlowBodyRequest,
    started: oneshot::Sender<()>,
) -> String {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(
            format!(
                "{} {} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                request.method, request.path, request.content_length
            )
                .as_bytes(),
        )
        .await
        .expect("write request");
    stream
        .write_all(request.first_chunk)
        .await
        .expect("write first body");
    started.send(()).expect("report partial body");
    let (mut reader, mut writer) = stream.into_split();
    let delayed_write = tokio::spawn(async move {
        tokio::time::sleep(request.pause).await;
        let _ = writer.write_all(request.rest).await;
    });
    let mut response = Vec::new();
    reader
        .read_to_end(&mut response)
        .await
        .expect("read response");
    delayed_write.abort();
    let _ = delayed_write.await;

    String::from_utf8(response).expect("HTTP text")
}

async fn server(
    runtime: Arc<HostRuntime<TestInit, TestPayload>>,
) -> (
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), RuntimeError>>,
) {
    let router = host_router(
        runtime,
        || TextAdapter(Vec::new()),
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit"))
            .with_status_path("/_ripht/status")
            .expect("status path"),
    );
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0")
        .await
        .expect("listener");
    let bound = listener.local_addr().expect("address");
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], bound.port()));
    let (shutdown, signal) = oneshot::channel();
    let task = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    (address, shutdown, task)
}

async fn request_frame_server(
    runtime: Arc<HostRuntime<TestInit, PhpRequestFrame>>,
) -> (
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), RuntimeError>>,
) {
    let router = host_router(
        runtime,
        || RequestFrameAdapter(Vec::new()),
        HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit")),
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

#[tokio::test]
async fn real_tcp_request_projects_listener_and_resolver_facts() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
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
    let (address, shutdown, task) = request_frame_server(Arc::clone(&runtime)).await;

    let response = raw_request(
        address,
        "POST http://example.test:8080/users?active=1 HTTP/1.1\r\nHost: example.test:8080\r\nCookie: first=1\r\nCookie: second=2\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await;
    let (_, body) = response.split_once("\r\n\r\n").expect("HTTP response body");
    let frame: PhpRequestFrame = serde_json::from_str(body).expect("request frame response");
    let connection = frame.connection().expect("connection metadata");

    assert_eq!(frame.method(), "POST");
    assert_eq!(frame.protocol(), "HTTP/1.1");
    assert_eq!(frame.request_uri(), "/users?active=1");
    assert_eq!(frame.query_string(), "active=1");
    assert_eq!(frame.script_name(), "/index.php");
    assert_eq!(frame.path_info(), "");
    assert_eq!(frame.body(), b"{}");
    assert!(frame.script_filename().ends_with("/public/index.php"));
    assert!(frame.document_root().ends_with("/public"));
    assert_eq!(frame.authority(), Some("example.test:8080"));
    assert_eq!(frame.target_scheme(), Some("http"));
    assert_eq!(connection.local_addr(), address);
    assert_eq!(connection.remote_addr().ip(), address.ip());
    assert_ne!(connection.remote_addr().port(), 0);
    assert!(!connection.tls());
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
async fn dynamic_request_trailers_are_rejected_before_worker_use() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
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
    let initial = runtime.status();
    let initial_worker = &initial.workers[0];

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

    let after_rejections = runtime.status();
    assert_eq!(after_rejections.queued, 0);
    assert_eq!(
        after_rejections.workers[0].generation,
        initial_worker.generation
    );
    assert_eq!(after_rejections.workers[0].pid, initial_worker.pid);
    assert_eq!(
        after_rejections.workers[0].state,
        ripht_server::WorkerState::Idle
    );
    assert_eq!(
        after_rejections.workers[0].request_count,
        initial_worker.request_count
    );

    let follow_up = request(address, "/after-trailers").await;
    assert!(follow_up.starts_with("HTTP/1.1 200"));
    assert!(follow_up.ends_with("generation-1:/after-trailers"));
    assert_has_date(&follow_up);
    let final_status = runtime.status();
    assert_eq!(final_status.queued, 0);
    assert_eq!(final_status.workers[0].generation.get(), 1);
    assert_eq!(
        final_status.workers[0].state,
        ripht_server::WorkerState::Idle
    );
    assert_eq!(final_status.workers[0].request_count, 1);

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
        HostRuntime::start(
            config(2, 2, Duration::from_secs(1)),
            vec![command(&marker), command(&marker)],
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

    let started = tokio::time::Instant::now();
    let (first, second) = tokio::join!(
        request(address, "/sleep/150"),
        request(address, "/sleep/150")
    );
    assert!(started.elapsed() < Duration::from_millis(275));
    assert!(first.starts_with("HTTP/1.1 200"));
    assert!(second.starts_with("HTTP/1.1 200"));
    assert_has_date(&first);
    assert_has_date(&second);
    assert_eq!(runtime.status().workers.len(), 2);

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn production_router_maps_overload_and_drain_to_service_unavailable() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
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
    let rejected = request_body(address, "POST", "/upload", &oversized).await;
    assert!(rejected.starts_with("HTTP/1.1 413"));
    assert!(rejected.ends_with("request body too large\n"));
    assert_has_date(&rejected);
    assert_eq!(runtime.status().queued, 0);
    let head_rejected = request_body(address, "HEAD", "/upload", &oversized).await;
    assert!(head_rejected.starts_with("HTTP/1.1 413"));
    assert!(head_rejected.contains("content-length: 23"));
    assert!(head_rejected.ends_with("\r\n\r\n"));
    let active = tokio::spawn(request(address, "/hang"));

    tokio::time::timeout(Duration::from_secs(1), async {
        while runtime.status().workers[0].state != ripht_server::WorkerState::Leased {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("active request");
    let queued = tokio::spawn(request(address, "/queued"));
    tokio::time::timeout(Duration::from_secs(1), async {
        while runtime.status().queued != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued request");

    let overloaded = request(address, "/excess").await;
    assert!(overloaded.starts_with("HTTP/1.1 503"));
    assert!(overloaded.contains("content-length: 29"));
    assert_has_date(&overloaded);
    assert_eq!(runtime.status().queued, 1);

    runtime
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("request shutdown");
    let draining = request(address, "/after-drain").await;
    assert!(draining.starts_with("HTTP/1.1 503"));
    let head_draining = request_method(address, "HEAD", "/after-drain").await;
    assert!(head_draining.starts_with("HTTP/1.1 503"));
    assert!(head_draining.contains("content-length: 29"));
    assert!(head_draining.ends_with("\r\n\r\n"));
    runtime.wait_stopped().await.expect("stopped");
    let active_response = active.await.expect("active task");
    let queued_response = queued.await.expect("queued task");
    assert!(active_response.starts_with("HTTP/1.1 503"));
    assert!(queued_response.starts_with("HTTP/1.1 503"));
    let status = runtime.status();
    assert_eq!(status.control.phase, ripht_server::ShutdownPhase::Stopped);
    assert_eq!(status.queued, 0);
    assert!(status.workers.iter().all(|worker| worker.pid.is_none()));

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
}

#[tokio::test]
async fn production_router_distinguishes_worker_failure_and_timeout() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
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
        while runtime.status().workers[0].state != ripht_server::WorkerState::Idle {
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

#[tokio::test]
async fn dropping_blocking_dispatch_aborts_project_and_reclaims_thread() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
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
    let status = runtime.status();
    assert_eq!(status.queued, 0);
    assert_eq!(status.workers[0].generation.get(), 1);
    assert_eq!(status.workers[0].state, ripht_server::WorkerState::Idle);
    assert_eq!(status.workers[0].request_count, 1);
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
        HostRuntime::start(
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
        while runtime.status().workers[0].state != ripht_server::WorkerState::Leased {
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
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let worker = &runtime.status().workers[0];
            if worker.generation.get() == 2 && worker.state == ripht_server::WorkerState::Idle {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled blocker replacement");

    let response = runtime
        .dispatch("/after-blocker-cancel", PathAdapter(Vec::new()))
        .await
        .expect("capacity restored after blocker cancellation");
    assert_eq!(response, "generation-2:/after-blocker-cancel");
    let status = runtime.status();
    assert_eq!(status.queued, 0);
    assert_eq!(status.workers[0].generation.get(), 2);
    assert_eq!(status.workers[0].state, ripht_server::WorkerState::Idle);
    assert_eq!(status.workers[0].request_count, 1);
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}

#[tokio::test]
async fn body_timeout_releases_capacity_for_follow_up_dynamic_request() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let runtime = Arc::new(
        HostRuntime::start(
            config(1, 1, Duration::from_millis(300)),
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

    let (blocker_entered_rx, mut blocker) =
        BlockingDispatch::start(Arc::clone(&runtime), "/reservation-blocker");
    blocker_entered_rx.await.expect("blocker reserved capacity");
    let initial = runtime.status();
    assert_eq!(initial.queued, 0);
    assert_eq!(initial.workers[0].generation.get(), 1);
    assert_eq!(initial.workers[0].state, ripht_server::WorkerState::Idle);
    assert_eq!(initial.workers[0].request_count, 0);

    let (body_started, body_started_rx) = oneshot::channel();
    let slow = tokio::spawn(slow_body_request(
        address,
        SlowBodyRequest {
            method: "POST",
            path: "/upload",
            content_length: 4,
            first_chunk: b"a",
            pause: Duration::from_millis(600),
            rest: b"bcd",
        },
        body_started,
    ));
    body_started_rx.await.expect("partial body started");
    let response = slow.await.expect("slow body task");

    assert!(response.starts_with("HTTP/1.1 408"));
    assert!(response.ends_with("request body timed out\n"));
    assert_has_date(&response);
    let after_timeout = runtime.status();
    assert_eq!(after_timeout.queued, 0);
    assert_eq!(after_timeout.workers[0].generation.get(), 1);
    assert_eq!(
        after_timeout.workers[0].state,
        ripht_server::WorkerState::Idle
    );
    assert_eq!(after_timeout.workers[0].request_count, 0);

    let follow_up_response = request(address, "/after-body-timeout").await;
    assert!(follow_up_response.starts_with("HTTP/1.1 200"));
    assert!(follow_up_response.ends_with("generation-1:/after-body-timeout"));
    assert_has_date(&follow_up_response);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let status = runtime.status();
            if status.queued == 0
                && status.workers[0].state == ripht_server::WorkerState::Idle
                && status.workers[0].request_count == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("follow-up completion status");

    blocker.continue_project();
    let blocker_result = blocker
        .wait(Duration::from_secs(1))
        .await
        .expect("blocking dispatch completion");
    assert!(matches!(blocker_result, Err(RuntimeError::RequestTimeout)));
    let final_status = runtime.status();
    assert_eq!(final_status.queued, 0);
    assert_eq!(final_status.workers[0].generation.get(), 1);
    assert_eq!(
        final_status.workers[0].state,
        ripht_server::WorkerState::Idle
    );
    assert_eq!(final_status.workers[0].request_count, 1);

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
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
        HostRuntime::start(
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
    tokio::time::timeout(Duration::from_secs(2), async {
        while runtime.status().workers[0].state != ripht_server::WorkerState::Dead {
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
