#![cfg(unix)]

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ripht_server::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpRequestFrame, PoolConfig, ResolverConfig,
    RestartPolicy, RuntimeAdapter, RuntimeError, ServeResolver, ShutdownRequest, WorkerCommand,
    WorkerCount, WorkerResponseFrame, host_router, serve_router,
};
use serde::{Deserialize, Serialize};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

#[derive(Clone, Serialize)]
struct TestInit {
    application: &'static str,
}

#[derive(Deserialize)]
struct MappedRequest {
    script_path: String,
    server_vars: Vec<(String, String)>,
    input: Vec<u8>,
}

struct RequestMapAdapter(Vec<u8>);

impl RuntimeAdapter<DynamicRequest> for RequestMapAdapter {
    type Payload = PhpRequestFrame;
    type Response = Vec<u8>;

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
        Ok(self.0)
    }
}

fn server_var<'a>(request: &'a MappedRequest, name: &str) -> Option<&'a str> {
    request
        .server_vars
        .iter()
        .find_map(|(key, value)| (key == name).then_some(value.as_str()))
}

#[tokio::test]
async fn real_http_request_maps_to_execution_context_in_worker() {
    let temp = tempdir().expect("temporary app");
    let public = temp.path().join("public");
    std::fs::create_dir(&public).expect("public directory");
    let script = public.join("index.php");
    std::fs::write(&script, "<?php").expect("PHP script");
    let resolver = ServeResolver::new(temp.path(), &ResolverConfig::default()).expect("resolver");
    let command = WorkerCommand::new(PathBuf::from(env!("CARGO_BIN_EXE_request-map-worker")))
        .expect("worker command")
        .arg("--worker");
    let pool = PoolConfig::new(
        WorkerCount::Fixed(NonZeroU32::new(1).expect("worker count")),
        NonZeroU32::new(1).expect("queue capacity"),
        NonZeroU32::new(100).expect("request limit"),
        Duration::from_secs(2),
        Duration::from_secs(1),
        Duration::from_millis(50),
        RestartPolicy::OnCrash,
    )
    .expect("pool config");
    let runtime = Arc::new(
        HostRuntime::start(
            pool,
            vec![command],
            TestInit {
                application: "request-map",
            },
            resolver,
        )
        .await
        .expect("host runtime"),
    );
    let router = host_router(
        Arc::clone(&runtime),
        || RequestMapAdapter(Vec::new()),
        HostRouterConfig::new(NonZeroUsize::new(1024).expect("body limit")),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("listener address");
    let (shutdown, signal) = oneshot::channel();
    let server = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(
            b"PROPFIND /users?active=1 HTTP/1.1\r\nHost: example.test:8080\r\nCookie: first=1\r\nCookie: second=2\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await
        .expect("request");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("response");
    let response = String::from_utf8(response).expect("HTTP response");
    let (_, body) = response.split_once("\r\n\r\n").expect("response body");
    let mapped: MappedRequest = serde_json::from_str(body).expect("mapped request");

    assert_eq!(server_var(&mapped, "REQUEST_METHOD"), Some("PROPFIND"));
    assert_eq!(server_var(&mapped, "REQUEST_URI"), Some("/users?active=1"));
    assert_eq!(server_var(&mapped, "QUERY_STRING"), Some("active=1"));
    assert_eq!(server_var(&mapped, "SCRIPT_NAME"), Some("/index.php"));
    assert_eq!(
        server_var(&mapped, "DOCUMENT_ROOT"),
        Some(
            public
                .canonicalize()
                .expect("canonical public directory")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(server_var(&mapped, "SERVER_NAME"), Some("example.test"));
    assert_eq!(server_var(&mapped, "SERVER_PORT"), Some("8080"));
    assert_eq!(server_var(&mapped, "SERVER_ADDR"), Some("127.0.0.1"));
    assert_eq!(server_var(&mapped, "REMOTE_ADDR"), Some("127.0.0.1"));
    assert_eq!(
        server_var(&mapped, "HTTP_COOKIE"),
        Some("first=1; second=2")
    );
    assert_eq!(
        server_var(&mapped, "CONTENT_TYPE"),
        Some("application/json")
    );
    assert_eq!(server_var(&mapped, "CONTENT_LENGTH"), Some("2"));
    assert_eq!(
        mapped.script_path,
        script
            .canonicalize()
            .expect("canonical script")
            .to_string_lossy()
    );
    assert_eq!(mapped.input, b"{}");

    shutdown.send(()).expect("server shutdown");
    server.await.expect("server task").expect("server");
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("runtime shutdown");
}
