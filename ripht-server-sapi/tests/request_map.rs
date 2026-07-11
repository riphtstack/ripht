#![cfg(unix)]

use std::io::{Read, Write};
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use ripht_php_sapi::RiphtSapi;
use ripht_server::{
    DynamicRequest, HostRouterConfig, HostRuntime, PROTOCOL_VERSION, PhpRequestFrame, PoolConfig,
    ResolverConfig, RestartPolicy, RuntimeAdapter, RuntimeError, ServeResolver, ShutdownRequest,
    WorkerCommand, WorkerCount, WorkerIdentity, WorkerInit, WorkerReady, WorkerRequest,
    WorkerResponseFrame, host_router, read_frame, serve_router, write_frame,
};
use ripht_server_sapi::{RequestMapErrorClass, execution_context};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

#[derive(Clone, Deserialize, Serialize)]
struct TestInit {
    application: String,
}

struct PhpAdapter {
    status: Option<u16>,
    body: Vec<u8>,
}

impl RuntimeAdapter<DynamicRequest> for PhpAdapter {
    type Payload = PhpRequestFrame;
    type Response = (http::StatusCode, Vec<u8>);

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        PhpRequestFrame::try_from_dynamic(request).map_err(Into::into)
    }

    fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        match frame {
            WorkerResponseFrame::Head { status, .. } => self.status = Some(*status),
            WorkerResponseFrame::Body { bytes, .. } => self.body.extend_from_slice(bytes),
            _ => {}
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        let status = http::StatusCode::from_u16(self.status.unwrap_or(500))
            .map_err(|error| RuntimeError::Io(std::io::Error::other(error)))?;

        Ok((status, self.body))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        return worker();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(real_php_request_mapping())
}

fn worker() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let init: WorkerInit<TestInit> = read_frame(&mut input)?.ok_or("missing init")?;
    let pid = NonZeroU32::new(std::process::id()).ok_or("zero PID")?;
    let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
    let php = RiphtSapi::instance();

    write_frame(
        &mut output,
        &WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity,
        },
    )?;

    while let Some(request) = read_frame::<WorkerRequest<PhpRequestFrame>>(&mut input)? {
        let (status, headers, body) = match execution_context(&request.payload) {
            Ok(context) => match php.execute(context) {
                Ok(mut result) => {
                    let headers = result
                        .all_headers()
                        .map(|header| (header.name().to_string(), header.value().to_string()))
                        .collect();
                    (result.status_code(), headers, result.take_body())
                }
                Err(_) => error_response(500),
            },
            Err(error) => match error.classification() {
                RequestMapErrorClass::BadRequest => error_response(400),
                RequestMapErrorClass::Server => error_response(500),
                _ => error_response(500),
            },
        };

        write_worker_response(
            &mut output,
            request.request_id,
            identity,
            status,
            headers,
            body,
        )?;
    }

    output.flush()?;
    let mut discard = Vec::new();
    let _ = input.read_to_end(&mut discard);

    Ok(())
}

fn error_response(status: u16) -> (u16, Vec<(String, String)>, Vec<u8>) {
    (
        status,
        vec![("content-type".to_string(), "text/plain".to_string())],
        if status == 400 {
            b"bad request\n".to_vec()
        } else {
            b"server error\n".to_vec()
        },
    )
}

fn write_worker_response(
    output: &mut impl Write,
    request_id: u64,
    identity: WorkerIdentity,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> Result<(), Box<dyn std::error::Error>> {
    write_frame(
        output,
        &WorkerResponseFrame::Head {
            request_id,
            identity,
            status,
            headers,
            shutdown: None,
        },
    )?;
    write_frame(
        output,
        &WorkerResponseFrame::Body {
            request_id,
            identity,
            bytes: body,
        },
    )?;
    write_frame(
        output,
        &WorkerResponseFrame::ResponseEnd {
            request_id,
            identity,
            shutdown: None,
        },
    )?;
    write_frame(
        output,
        &WorkerResponseFrame::RequestDone {
            request_id,
            identity,
            shutdown: None,
        },
    )?;

    Ok(())
}

async fn real_php_request_mapping() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempdir()?;
    let public = temp.path().join("public");
    std::fs::create_dir(&public)?;
    std::fs::write(
        public.join("index.php"),
        r#"<?php
header('Content-Type: application/json');
echo json_encode([
    'pid' => getmypid(),
    'server' => [
        'host' => $_SERVER['HTTP_HOST'] ?? null,
        'name' => $_SERVER['SERVER_NAME'] ?? null,
        'port' => $_SERVER['SERVER_PORT'] ?? null,
        'feature' => $_SERVER['HTTP_X_FEATURE'] ?? null,
        'cookie' => $_SERVER['HTTP_COOKIE'] ?? null,
        'content_type' => $_SERVER['CONTENT_TYPE'] ?? null,
        'content_length' => $_SERVER['CONTENT_LENGTH'] ?? null,
        'te' => $_SERVER['HTTP_TE'] ?? null,
    ],
    'cookies' => $_COOKIE,
]);
"#,
    )?;

    let resolver = ServeResolver::new(temp.path(), &ResolverConfig::default())?;
    let command = WorkerCommand::new(std::env::current_exe()?)?.arg("--worker");
    let pool = PoolConfig::new(
        WorkerCount::Fixed(NonZeroU32::new(1).ok_or("worker count")?),
        NonZeroU32::new(1).ok_or("queue capacity")?,
        NonZeroU32::new(100).ok_or("request limit")?,
        Duration::from_secs(3),
        Duration::from_secs(1),
        Duration::from_millis(50),
        RestartPolicy::OnCrash,
    )?;
    let runtime = Arc::new(
        HostRuntime::start(
            pool,
            vec![command],
            TestInit {
                application: "request-map".to_string(),
            },
            resolver,
        )
        .await?,
    );
    let router = host_router(
        Arc::clone(&runtime),
        || PhpAdapter {
            status: None,
            body: Vec::new(),
        },
        HostRouterConfig::new(NonZeroUsize::new(1024).ok_or("body limit")?),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown, signal) = oneshot::channel();
    let server = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    let response = request(
        address,
        "POST http://target.test:8443/users?active=1 HTTP/1.1\r\nHost: stale.test:8080\r\nX-Feature: first\r\nX-Feature: second\r\nCookie: first=1\r\nCookie: second=2\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await?;
    assert_eq!(response.status, 200);
    let mapped: Value = serde_json::from_slice(&response.body)?;
    assert_eq!(mapped["server"]["host"], "target.test:8443");
    assert_eq!(mapped["server"]["name"], "target.test");
    assert_eq!(mapped["server"]["port"], address.port().to_string());
    assert_eq!(mapped["server"]["feature"], "first, second");
    assert_eq!(mapped["server"]["cookie"], "first=1; second=2");
    assert_eq!(mapped["server"]["content_type"], "application/json");
    assert_eq!(mapped["server"]["content_length"], "2");
    assert_eq!(mapped["cookies"]["first"], "1");
    assert_eq!(mapped["cookies"]["second"], "2");
    let worker_pid = mapped["pid"].clone();

    let response = request(
        address,
        "GET / HTTP/1.1\r\nHost: target.test\r\nX-Foo: first\r\nX_Foo: second\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(
        response.status,
        400,
        "{}",
        String::from_utf8_lossy(&response.body)
    );

    let response = request(
        address,
        "POST / HTTP/1.1\r\nHost: target.test\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(response.status, 200);
    let mapped: Value = serde_json::from_slice(&response.body)?;
    assert_eq!(mapped["pid"], worker_pid);
    assert_eq!(mapped["server"]["content_length"], "0");

    let response = request(
        address,
        "POST / HTTP/1.1\r\nHost: target.test\r\nContent-Type: not a media type\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(response.status, 400);

    shutdown.send(()).map_err(|_| "server already stopped")?;
    server.await??;
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await?;

    verify_modern_php_projection(&public)?;

    Ok(())
}

fn verify_modern_php_projection(
    public: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let script = public.join("index.php");
    for (protocol, authority, scheme, tls, headers) in [
        (
            "HTTP/2.0",
            Some("h2.test:8443"),
            "http",
            false,
            vec![("te", b"trailers".as_slice())],
        ),
        (
            "HTTP/3.0",
            None,
            "https",
            true,
            vec![
                ("host", b"h3.test:9443".as_slice()),
                ("te", b"Trailers, trailers".as_slice()),
            ],
        ),
    ] {
        let frame: PhpRequestFrame = serde_json::from_value(json!({
            "version": 2,
            "method": "GET",
            "protocol": protocol,
            "request_uri": "/",
            "query_string": "",
            "headers": headers,
            "body": [],
            "script_filename": script,
            "script_name": "/index.php",
            "path_info": "",
            "document_root": public,
            "authority": authority,
            "target_scheme": scheme,
            "connection": {
                "remote_addr": "127.0.0.1:49152",
                "local_addr": "127.0.0.1:9000",
                "tls": tls
            }
        }))?;
        let expected_host = authority.unwrap_or("h3.test:9443");
        let mut result = RiphtSapi::instance().execute(execution_context(&frame)?)?;
        let mapped: Value = serde_json::from_slice(&result.take_body())?;
        assert_eq!(mapped["server"]["host"], expected_host);
        assert_eq!(mapped["server"]["te"], Value::Null);
    }

    Ok(())
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

async fn request(
    address: std::net::SocketAddr,
    request: &str,
) -> Result<HttpResponse, Box<dyn std::error::Error>> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let boundary = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("response header boundary")?;
    let head = std::str::from_utf8(&response[..boundary])?;
    let status = head
        .split_ascii_whitespace()
        .nth(1)
        .ok_or("response status")?
        .parse()?;

    Ok(HttpResponse {
        status,
        body: response[boundary + 4..].to_vec(),
    })
}
