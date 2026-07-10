#![cfg(unix)]

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ripht_server::{
    DynamicRequest, HostRuntime, PoolConfig, ResolverConfig, RestartPolicy, RuntimeAdapter,
    RuntimeError, ServeResolver, ShutdownRequest, WorkerCommand, WorkerCount, WorkerResponseFrame,
    host_router, serve_router,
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

fn command(marker: &Path) -> WorkerCommand {
    WorkerCommand::new(PathBuf::from(env!("CARGO_BIN_EXE_ripht-server-smoke")))
        .expect("command")
        .arg("--worker")
        .arg("normal")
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

    ServeResolver::new(temp.path(), &ResolverConfig::default()).expect("resolver")
}

async fn request(address: std::net::SocketAddr, path: &str) -> String {
    request_method(address, "GET", path).await
}

async fn request_method(address: std::net::SocketAddr, method: &str, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("write request");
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
    let router = host_router(runtime, || TextAdapter(Vec::new()));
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
    let head_refusal = request_method(address, "HEAD", "/.env").await;
    assert!(head_refusal.starts_with("HTTP/1.1 403"));
    assert!(head_refusal.contains("content-length: 10"));
    assert!(head_refusal.ends_with("\r\n\r\n"));

    let started = tokio::time::Instant::now();
    let (first, second) = tokio::join!(
        request(address, "/sleep/150"),
        request(address, "/sleep/150")
    );
    assert!(started.elapsed() < Duration::from_millis(275));
    assert!(first.starts_with("HTTP/1.1 200"));
    assert!(second.starts_with("HTTP/1.1 200"));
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
    assert_eq!(runtime.status().queued, 1);

    runtime
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("request shutdown");
    let draining = request(address, "/after-drain").await;
    assert!(draining.starts_with("HTTP/1.1 503"));
    runtime.wait_stopped().await.expect("stopped");
    assert!(
        active
            .await
            .expect("active task")
            .starts_with("HTTP/1.1 503")
            || runtime.status().control.phase == ripht_server::ShutdownPhase::Stopped
    );
    let _ = queued.await.expect("queued task");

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

    shutdown.send(()).expect("server shutdown");
    task.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}
