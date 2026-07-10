use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::Uri;
use axum::routing::get;
use ripht_server::{
    HostRuntime, PoolConfig, ResolverConfig, RestartPolicy, RuntimeAdapter, RuntimeError,
    ServeMode, ServePlan, ServeRequest, ServeResolver, ShutdownPhase, ShutdownRequest,
    WorkerCommand, WorkerCount, WorkerResponseFrame, serve_router,
};
use serde::Serialize;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, oneshot};

#[derive(Clone, Serialize)]
struct TestInit {
    application: &'static str,
}

#[derive(Serialize)]
struct TestRequest {
    path: String,
}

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

    fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        if let WorkerResponseFrame::Body { bytes, .. } = frame {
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
    WorkerCommand::new(PathBuf::from(env!("CARGO_BIN_EXE_ripht-server-smoke")))
        .expect("command")
        .arg("--worker")
        .arg(mode)
        .arg(marker.to_string_lossy())
}

fn command_with_env(mode: &str, marker: &Path, name: &str, value: &str) -> WorkerCommand {
    command(mode, marker).env(name, value)
}

fn config(workers: u32, max_requests: u32, startup: Duration) -> PoolConfig {
    PoolConfig::new(
        WorkerCount::Fixed(NonZeroU32::new(workers).expect("workers")),
        NonZeroU32::new(4).expect("queue"),
        NonZeroU32::new(max_requests).expect("max requests"),
        Duration::from_secs(2),
        startup,
        Duration::from_millis(100),
        RestartPolicy::OnCrash,
    )
    .expect("pool config")
    .with_idle_timeout(Duration::from_millis(10))
    .expect("idle timeout")
}

fn resolver(temp: &TempDir) -> ServeResolver {
    let public = temp.path().join("public");

    std::fs::create_dir_all(&public).expect("public root");
    std::fs::write(public.join("index.php"), "<?php").expect("entry");
    std::fs::write(public.join("asset.txt"), "static").expect("asset");
    std::fs::write(public.join("script.php"), "<?php").expect("script");
    let config = ResolverConfig {
        mode: ServeMode::ScriptFile,
        ..ResolverConfig::default()
    };

    ServeResolver::new(temp.path(), &config).expect("resolver")
}

async fn dynamic(
    State(runtime): State<Arc<Mutex<HostRuntime<TestInit, TestRequest>>>>,
    uri: Uri,
) -> String {
    runtime
        .lock()
        .await
        .dispatch(uri.path().to_string(), TextAdapter::new())
        .await
        .expect("dispatch")
}

async fn http_get(address: std::net::SocketAddr, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("request");
    let mut response = Vec::new();

    stream.read_to_end(&mut response).await.expect("response");

    String::from_utf8(response).expect("HTTP text")
}

#[cfg(unix)]
#[tokio::test]
async fn host_runtime_owns_queue_recycles_crashes_status_and_drain() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let commands = vec![command("normal", &marker), command("normal", &marker)];
    let runtime = HostRuntime::start(
        config(2, 1, Duration::from_secs(1)),
        commands,
        TestInit {
            application: "smoke",
        },
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let runtime = Arc::new(Mutex::new(runtime));

    {
        let mut runtime = runtime.lock().await;
        assert_eq!(runtime.status().workers.len(), 2);
        assert!(matches!(
            runtime.resolve(&ServeRequest::get("/asset.txt")),
            ServePlan::StaticFile(_)
        ));
        let ServePlan::PhpScriptFile(plan) =
            runtime.resolve(&ServeRequest::get("/script.php/orders/42"))
        else {
            panic!("script-file plan");
        };
        assert_eq!(plan.path_info, "/orders/42");

        runtime
            .admit(TestRequest {
                path: "/queued-one".to_string(),
            })
            .expect("first queued");
        runtime
            .admit(TestRequest {
                path: "/queued-two".to_string(),
            })
            .expect("second queued");
        runtime
            .dispatch_next(0, |_| Ok(()))
            .await
            .expect("slot zero");
        runtime
            .dispatch_next(1, |_| Ok(()))
            .await
            .expect("slot one");
        assert_eq!(runtime.status().queued, 0);
        assert!(
            runtime
                .status()
                .workers
                .iter()
                .all(|worker| worker.generation.get() == 2)
        );
    }

    let router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .fallback(dynamic)
        .with_state(Arc::clone(&runtime));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("address");
    let (shutdown, signal) = oneshot::channel();
    let server = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    assert!(
        http_get(address, "/orders/42")
            .await
            .contains("generation-2:/orders/42")
    );
    shutdown.send(()).expect("server shutdown");
    server.await.expect("server task").expect("server");

    let mut runtime = runtime.lock().await;
    let generation_after_http = runtime.status().workers[0].generation;
    assert!(generation_after_http >= NonZeroU64::new(3).expect("generation"));
    let crash = runtime
        .dispatch("/crash".to_string(), TextAdapter::new())
        .await;
    assert!(matches!(crash, Err(RuntimeError::UnexpectedEof)));
    assert!(
        runtime
            .status()
            .workers
            .iter()
            .any(|worker| worker.generation > generation_after_http)
    );
    let idle_slot = runtime
        .status()
        .workers
        .iter()
        .find(|worker| worker.state == ripht_server::WorkerState::Idle)
        .expect("idle worker")
        .slot_id;
    let idle_generation = runtime.status().workers[idle_slot as usize].generation;
    assert!(
        runtime
            .recycle_idle(idle_slot, Duration::from_millis(10))
            .await
            .expect("idle recycle")
    );
    assert!(runtime.status().workers[idle_slot as usize].generation > idle_generation);
    let outcome = runtime
        .shutdown(
            ShutdownRequest::graceful(
                Some("smoke".to_string()),
                Some(Duration::from_millis(50)),
                Some(Duration::from_millis(200)),
            )
            .expect("shutdown request"),
            |_, _| Ok(()),
        )
        .await
        .expect("shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert!(outcome.abandoned.is_empty());
    for pid in marker_pids(&marker) {
        assert!(!process_exists(pid), "worker {pid} remains alive");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn worker_command_uses_only_explicit_environment() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let mut runtime = HostRuntime::start(
        config(1, 10, Duration::from_secs(1)),
        vec![command_with_env(
            "normal",
            &marker,
            "RIPHT_SERVER_EXPLICIT_ENV",
            "visible",
        )],
        TestInit {
            application: "smoke",
        },
        resolver(&temp),
    )
    .await
    .expect("runtime");

    let explicit = runtime
        .dispatch(
            "/env/RIPHT_SERVER_EXPLICIT_ENV".to_string(),
            TextAdapter::new(),
        )
        .await
        .expect("explicit env");
    let ambient = runtime
        .dispatch("/env/PATH".to_string(), TextAdapter::new())
        .await
        .expect("ambient env");

    assert_eq!(explicit, "RIPHT_SERVER_EXPLICIT_ENV=visible");
    assert_eq!(ambient, "PATH=<missing>");
    runtime
        .shutdown(
            ShutdownRequest::graceful(None, None, None).expect("shutdown request"),
            |_, _| Ok(()),
        )
        .await
        .expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn startup_failures_reap_exact_spawned_processes() {
    for (mode, expected) in [
        ("hang-ready", "startup timeout"),
        ("wrong-identity", "protocol"),
        ("truncated-ready", "unexpected eof"),
    ] {
        let temp = TempDir::new().expect("tempdir");
        let marker = temp.path().join("pid");
        let result = HostRuntime::<TestInit, TestRequest>::start(
            config(1, 10, Duration::from_millis(500)),
            vec![command(mode, &marker)],
            TestInit {
                application: "smoke",
            },
            resolver(&temp),
        )
        .await;
        let error = match result {
            Ok(_) => panic!("{mode} unexpectedly started"),
            Err(error) => error,
        };

        match expected {
            "startup timeout" => assert!(matches!(error, RuntimeError::StartupTimeout)),
            "protocol" => assert!(matches!(error, RuntimeError::Protocol(_))),
            "unexpected eof" => assert!(match error {
                RuntimeError::UnexpectedEof => true,
                RuntimeError::Io(io) => io.kind() == std::io::ErrorKind::UnexpectedEof,
                _ => false,
            }),
            _ => unreachable!(),
        }
        for pid in marker_pids(&marker) {
            assert!(!process_exists(pid), "failed startup left {pid} alive");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_deadline_cancels_hung_request_and_reaps_child() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pid");
    let mut runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(1, 10, Duration::from_secs(1)),
        vec![command("normal", &marker)],
        TestInit {
            application: "smoke",
        },
        resolver(&temp),
    )
    .await
    .expect("runtime");

    runtime
        .admit(TestRequest {
            path: "/hang".to_string(),
        })
        .expect("hung request");
    let abandoned_id = runtime
        .admit(TestRequest {
            path: "/not-dispatched".to_string(),
        })
        .expect("queued request");
    let started = tokio::time::Instant::now();
    let outcome = runtime
        .shutdown(
            ShutdownRequest::graceful(
                Some("deadline smoke".to_string()),
                Some(Duration::from_millis(25)),
                Some(Duration::from_millis(100)),
            )
            .expect("shutdown request"),
            |_, _| Ok(()),
        )
        .await
        .expect("deadline shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_eq!(outcome.abandoned.len(), 1);
    assert_eq!(outcome.abandoned[0].request_id, abandoned_id);
    assert!(started.elapsed() < Duration::from_millis(500));
    for pid in marker_pids(&marker) {
        assert!(!process_exists(pid), "hung worker {pid} remains alive");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn forced_shutdown_abandons_queue_and_reaps_every_child() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let mut runtime = HostRuntime::start(
        config(2, 10, Duration::from_secs(1)),
        vec![command("normal", &marker), command("normal", &marker)],
        TestInit {
            application: "smoke",
        },
        resolver(&temp),
    )
    .await
    .expect("runtime");

    let abandoned_id = runtime
        .admit(TestRequest {
            path: "/abandoned".to_string(),
        })
        .expect("queued request");
    let outcome = runtime
        .shutdown(
            ShutdownRequest::forced(Some("forced smoke".to_string())),
            |_, _| Ok(()),
        )
        .await
        .expect("forced shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert_eq!(outcome.abandoned.len(), 1);
    assert_eq!(outcome.abandoned[0].request_id, abandoned_id);
    for pid in marker_pids(&marker) {
        assert!(!process_exists(pid), "forced worker {pid} remains alive");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn hard_deadline_is_global_across_non_cooperative_children() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let mut runtime = HostRuntime::<TestInit, TestRequest>::start(
        config(3, 10, Duration::from_secs(1)),
        vec![
            command("ignore-eof", &marker),
            command("ignore-eof", &marker),
            command("ignore-eof", &marker),
        ],
        TestInit {
            application: "smoke",
        },
        resolver(&temp),
    )
    .await
    .expect("runtime");
    let started = tokio::time::Instant::now();
    let outcome = runtime
        .shutdown(
            ShutdownRequest::graceful(
                Some("global deadline".to_string()),
                None,
                Some(Duration::from_millis(120)),
            )
            .expect("shutdown request"),
            |_, _| Ok(()),
        )
        .await
        .expect("bounded shutdown");

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
    assert!(started.elapsed() < Duration::from_millis(250));
    for pid in marker_pids(&marker) {
        assert!(
            !process_exists(pid),
            "non-cooperative worker {pid} remains alive"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn drain_failure_does_not_spawn_hung_replacement() {
    let temp = TempDir::new().expect("tempdir");
    let marker = temp.path().join("pids");
    let mut runtime = HostRuntime::start(
        config(2, 10, Duration::from_secs(1)),
        vec![
            command("hang-replacement", &marker),
            command("normal", &marker),
        ],
        TestInit {
            application: "smoke",
        },
        resolver(&temp),
    )
    .await
    .expect("runtime");

    runtime
        .admit(TestRequest {
            path: "/crash".to_string(),
        })
        .expect("crash request");
    runtime
        .admit(TestRequest {
            path: "/queued".to_string(),
        })
        .expect("queued request");
    let started = tokio::time::Instant::now();
    let result = runtime
        .shutdown(
            ShutdownRequest::graceful(
                Some("failed drain".to_string()),
                Some(Duration::from_millis(500)),
                Some(Duration::from_millis(700)),
            )
            .expect("shutdown request"),
            |_, _| Ok(()),
        )
        .await;

    assert!(matches!(result, Err(RuntimeError::UnexpectedEof)));
    assert!(started.elapsed() < Duration::from_millis(300));
    assert_eq!(marker_pids(&marker).len(), 2, "replacement was spawned");
    assert_eq!(runtime.status().queued, 1);
    assert!(
        runtime.status().workers.iter().all(|worker| {
            worker.pid.is_none() && worker.state == ripht_server::WorkerState::Dead
        })
    );
    for pid in marker_pids(&marker) {
        assert!(!process_exists(pid), "crashed worker {pid} remains alive");
    }

    let outcome = runtime
        .shutdown(
            ShutdownRequest::forced(Some("cleanup".to_string())),
            |_, _| Ok(()),
        )
        .await
        .expect("forced cleanup");
    assert_eq!(outcome.abandoned.len(), 1);
}

#[cfg(unix)]
fn marker_pids(marker: &Path) -> Vec<u32> {
    std::fs::read_to_string(marker)
        .expect("PID marker")
        .lines()
        .map(|line| line.parse().expect("PID"))
        .collect()
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}
