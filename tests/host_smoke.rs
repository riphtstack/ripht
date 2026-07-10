use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::Uri;
use axum::routing::get;
use ripht_server::{
    ChildWorker, CompletionAction, Job, PoolConfig, RestartPolicy, RuntimeError, ShutdownPhase,
    ShutdownRequest, SmokeInit, SmokeRequest, WorkerCommand, WorkerCount, WorkerExit, WorkerPool,
    WorkerResponseFrame, serve_router,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, oneshot};

fn command() -> WorkerCommand {
    WorkerCommand {
        program: PathBuf::from(env!("CARGO_BIN_EXE_ripht-server-smoke")),
        args: vec!["--worker".to_string()],
        env: BTreeMap::new(),
        current_dir: None,
    }
}

fn pool() -> WorkerPool<SmokeRequest> {
    let config = PoolConfig::new(
        WorkerCount::Fixed(NonZeroU32::MIN),
        NonZeroU32::new(2).expect("queue"),
        NonZeroU32::MIN,
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_secs(1),
        RestartPolicy::OnCrash,
    )
    .expect("config");

    WorkerPool::from_fixed(config).expect("pool")
}

struct AppState {
    worker: Option<ChildWorker>,
    pool: WorkerPool<SmokeRequest>,
    sequence: u64,
}

async fn dynamic(State(state): State<Arc<Mutex<AppState>>>, uri: Uri) -> String {
    let mut state = state.lock().await;
    state.sequence += 1;
    let request_id = state.sequence;

    state
        .pool
        .admit(Job {
            request_id,
            payload: SmokeRequest {
                path: uri.path().to_string(),
            },
        })
        .expect("admit");
    let lease = state.pool.lease_next(0).expect("lease").expect("job");
    let worker = state.worker.as_mut().expect("worker");
    let frames = worker
        .execute_collect(
            lease.job.request_id,
            lease.job.payload,
            Duration::from_secs(2),
        )
        .await
        .expect("execute");
    assert_eq!(
        state
            .pool
            .complete(lease.worker, request_id)
            .expect("complete"),
        CompletionAction::Recycle
    );

    frames
        .into_iter()
        .find_map(|frame| match frame {
            WorkerResponseFrame::Body { bytes, .. } => String::from_utf8(bytes).ok(),
            _ => None,
        })
        .expect("body")
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("request");
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.expect("response");

    String::from_utf8(bytes).expect("http text")
}

#[tokio::test]
async fn real_http_shell_dispatches_fake_worker_and_drains_without_orphan() {
    let worker = ChildWorker::spawn(
        &command(),
        0,
        NonZeroU64::MIN,
        SmokeInit {
            application: "smoke".to_string(),
        },
        Duration::from_secs(2),
    )
    .await
    .expect("worker");
    let identity = worker.identity();
    let mut pool = pool();
    pool.mark_ready(identity).expect("ready");
    let state = Arc::new(Mutex::new(AppState {
        worker: Some(worker),
        pool,
        sequence: 0,
    }));
    let router = Router::new()
        .route("/asset.txt", get(|| async { "static-http" }))
        .fallback(dynamic)
        .with_state(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("address");
    let (shutdown, signal) = oneshot::channel();
    let server = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    assert!(http_get(addr, "/asset.txt").await.contains("static-http"));
    assert!(
        http_get(addr, "/orders/42")
            .await
            .contains("front-controller:/orders/42")
    );
    shutdown.send(()).expect("shutdown signal");
    server.await.expect("server task").expect("server");

    let mut state = state.lock().await;
    state
        .pool
        .request_shutdown(ShutdownRequest::graceful(None, None, None).expect("request"))
        .expect("drain");
    let worker = state.worker.take().expect("worker");
    assert!(
        worker
            .stop(Duration::from_secs(1))
            .await
            .expect("reap")
            .success()
    );
    state
        .pool
        .worker_exited(identity, WorkerExit::Recycle)
        .expect("stopped");
    assert_eq!(
        state.pool.advance_shutdown(Duration::ZERO).phase,
        ShutdownPhase::Stopped
    );
}

#[tokio::test]
async fn timeout_and_protocol_failure_invalidate_and_reap_worker() {
    for path in ["/hang", "/malformed"] {
        let mut worker = ChildWorker::spawn(
            &command(),
            0,
            NonZeroU64::MIN,
            SmokeInit {
                application: "smoke".to_string(),
            },
            Duration::from_secs(2),
        )
        .await
        .expect("worker");
        let result = worker
            .execute_collect(
                1,
                SmokeRequest {
                    path: path.to_string(),
                },
                Duration::from_millis(50),
            )
            .await;

        assert!(matches!(
            result,
            Err(RuntimeError::RequestTimeout | RuntimeError::Protocol(_))
        ));
        assert!(!worker.is_live());
        let _ = worker.stop(Duration::ZERO).await.expect("already reaped");
    }
}
