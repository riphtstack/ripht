//! A complete HTTP host with a real worker pool, whose worker runs no PHP.
//!
//! One binary, two roles: run normally it starts `HostRuntime` +
//! `host_router` and serves HTTP; re-executed as a worker it becomes the
//! pool's worker process, speaking the framed protocol over stdin/stdout
//! and echoing each request back as JSON. This is the full production
//! wiring; a PHP worker differs only in what runs between `Request` and
//! the response frames.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht-host --example echo_host`, then curl the echo or status route.
//! Stop with Ctrl-C to drain the host and reap its worker.

use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use ripht_host::{
    DynamicRequest, FrameBytes, HostRouterConfig, HostRuntime, PhpResponseEvent, PoolConfig,
    ProcessModel, ResolverConfig, RuntimeAdapter, RuntimeError, ServeResolver, ShutdownRequest,
    WorkerCommand, WorkerCount, host_router, serve_router,
};
use serde::{Deserialize, Serialize};

/// Init payload every worker receives once at spawn.
#[derive(Clone, Deserialize, Serialize)]
struct EchoInit {
    banner: String,
}

/// What the host sends the worker per request.
#[derive(Deserialize, Serialize)]
struct EchoPayload {
    method: String,
    path: String,
    query: String,
}

/// The payload is all JSON.
impl FrameBytes for EchoPayload {}

/// Adapter: HTTP request -> payload, response frames -> HTTP body.
#[derive(Default)]
struct EchoAdapter {
    body: Vec<u8>,
}

impl RuntimeAdapter<DynamicRequest> for EchoAdapter {
    type Payload = EchoPayload;
    type Response = Vec<u8>;

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        Ok(EchoPayload {
            method: request.method.to_string(),
            path: request.path.clone(),
            query: request.plan.query_string.clone(),
        })
    }

    fn emit(&mut self, frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if let PhpResponseEvent::Body { bytes } = frame {
            self.body.extend_from_slice(bytes);
        }
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(self.body)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if ripht_php_worker::is_worker_process() {
        return private_echo_worker::run();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve())
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    // Minimal docroot so the resolver has a public root to guard.
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join("public"))?;
    std::fs::write(
        root.path().join("public/index.php"),
        "<?php // front controller placeholder",
    )?;
    let resolver = ServeResolver::new(root.path(), &ResolverConfig::default())?;

    // The pool re-executes THIS binary for each slot; the engine's own token
    // is what tells the child which of the two it is.
    let command = WorkerCommand::new(std::env::current_exe()?)?
        .env(ripht_php_worker::WORKER_ENV, ripht_php_worker::WORKER_TOKEN);
    // The echo worker responds to an executed worker's handshake on its own stdin
    // and stdout.
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .process_model(ProcessModel::Exec)
        .queue(NonZeroU32::new(64).expect("queue"))
        .request_timeout(Duration::from_secs(10))
        .startup_timeout(Duration::from_secs(5))
        .shutdown_grace(Duration::from_secs(1))
        .build()?;

    let runtime = Arc::new(
        HostRuntime::start(
            config,
            vec![command],
            EchoInit {
                banner: "echo-host".to_string(),
            },
            resolver,
        )
        .await?,
    );

    let router_config = HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("limit"))
        .with_status_path("/_ripht/status")?;
    let router = host_router(Arc::clone(&runtime), EchoAdapter::default, router_config);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:9095").await?;
    eprintln!("echo host listening on {}", listener.local_addr()?);
    eprintln!("try: curl 'http://127.0.0.1:9095/hello?x=1'");
    eprintln!("status: curl 'http://127.0.0.1:9095/_ripht/status'");

    let shutdown_runtime = Arc::clone(&runtime);
    serve_router(listener, router, async move {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl-C handler");
        let request = ShutdownRequest::graceful()
            .reason("Ctrl-C")
            .drain(Duration::from_secs(2))
            .deadline(Duration::from_secs(5))
            .build()
            .expect("ordered shutdown deadlines");
        shutdown_runtime
            .shutdown(request)
            .await
            .expect("shutdown host");
    })
    .await;

    Ok(())
}

/// The worker half: handshake, then echo every request as JSON.
mod private_echo_worker {
    use std::num::NonZeroU32;

    use super::{EchoInit, EchoPayload};
    use ripht_php_worker::{
        PROTOCOL_VERSION, WorkerExecutionReport, WorkerIdentity, WorkerInit, WorkerInputFrame,
        WorkerReady, WorkerResponseFrame, WorkerRuntimeIdentity, read_frame, read_versioned_frame,
        write_frame, write_versioned_frame,
    };

    pub(super) fn run() -> Result<(), Box<dyn std::error::Error>> {
        let mut stdin = std::io::stdin().lock();
        let mut stdout = std::io::stdout().lock();

        let init: WorkerInit<EchoInit> =
            read_versioned_frame(&mut stdin)?.ok_or("host closed before init")?;
        let identity = WorkerIdentity::new(
            init.slot_id,
            init.generation,
            NonZeroU32::new(std::process::id()).ok_or("pid")?,
        );
        write_versioned_frame(
            &mut stdout,
            &WorkerReady {
                protocol: PROTOCOL_VERSION,
                identity,
                runtime: WorkerRuntimeIdentity::try_new(
                    "fixture:echo-host",
                    "fixture",
                    Vec::new(),
                )?,
                extension_fingerprint: String::new(),
            },
        )?;

        while let Some(frame) = read_frame::<WorkerInputFrame<EchoPayload>>(&mut stdin)? {
            let WorkerInputFrame::Request {
                request_id,
                identity,
                payload,
                ..
            } = frame
            else {
                continue;
            };

            let body = serde_json::json!({
                "banner": init.payload.banner,
                "echo": { "method": payload.method, "path": payload.path, "query": payload.query },
            })
            .to_string();

            write_frame(
                &mut stdout,
                &WorkerResponseFrame::Head {
                    request_id,
                    identity,
                    status: 200,
                    headers: vec![("content-type".to_string(), b"application/json".to_vec())],
                },
            )?;
            write_frame(
                &mut stdout,
                &WorkerResponseFrame::Body {
                    request_id,
                    identity,
                    bytes: body.into_bytes(),
                },
            )?;
            write_frame(
                &mut stdout,
                &WorkerResponseFrame::ResponseEnd {
                    request_id,
                    identity,
                },
            )?;
            write_frame(
                &mut stdout,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report: WorkerExecutionReport::success(200),
                },
            )?;
        }

        Ok(())
    }
}
