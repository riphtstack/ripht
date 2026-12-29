//! Request bodies, uploaded files, form fields, responses and header values between
//! an HTTP client and a PHP script, at sizes up to the body limit and with every byte.
//!
//! The worker is this binary in `--worker` mode.

use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::time::Duration;

use ripht_host::{
    DynamicRequest, HostRouterConfig, MAX_BODY_BYTES, PhpRequestPayload, PhpResponseEvent,
    PoolConfig, ResolverConfig, RuntimeAdapter, RuntimeError, ServeResolver, ServerBuilder,
    ShutdownRequest, WorkerCommand, WorkerCount, project_request,
};
use ripht_php_sapi::{Engine, SapiConfig};
use ripht_php_worker::{
    PhpWorker, WorkerEngine, WorkerRuntimeIdentity, WorkerRuntimeIdentityError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const MIB: usize = 1024 * 1024;

const SIZES: [usize; 5] = [1, 8 * MIB, 31 * MIB, 33 * MIB, MAX_BODY_BYTES.get()];

const BOUNDARY: &str = "between-the-parts";

/// Responds with the digest of the upload, or with the upload itself, in one
/// piece at the end or flushed piece by piece.
const SCRIPT: &str = r#"<?php

declare(strict_types=1);

$upload = $_FILES['upload']['tmp_name'] ?? 'php://input';

switch ($_SERVER['REQUEST_URI']) {
    case '/digest':
        echo hash_file('sha256', $upload);
        break;
    case '/whole':
        readfile($upload);
        break;
    case '/flushed':
        $input = fopen($upload, 'rb') ?: throw new RuntimeException('no upload');
        while (!feof($input)) {
            echo fread($input, 1 << 20);
            flush();
        }
        break;
    case '/header':
        header("X-Bytes: {$_SERVER['HTTP_X_BYTES']}");
        echo bin2hex($_SERVER['HTTP_X_BYTES']);
        break;
    case '/fields?name=Zo%C3%AB':
        echo "{$_GET['name']} in {$_POST['city']}";
        break;
}
"#;

#[derive(Clone, Deserialize, Serialize)]
struct TestInit;

struct PhpAdapter;

impl RuntimeAdapter<DynamicRequest> for PhpAdapter {
    type Payload = PhpRequestPayload;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, _event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

fn main() -> TestResult {
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        return worker();
    }

    tokio::runtime::Runtime::new()?.block_on(bodies_and_headers_arrive_whole())?;
    eprintln!("php_bodies: every size and every byte arrived");

    Ok(())
}

fn worker() -> TestResult {
    Engine::configure(
        SapiConfig::new()
            .ini_entry("post_max_size", "0")
            .ini_entry("upload_max_filesize", "128M"),
    )?;
    PhpWorker::new(|_init: TestInit| {
        Engine::start().expect("engine failed to start");
        Ok::<_, WorkerRuntimeIdentityError>(WorkerEngine::new(WorkerRuntimeIdentity::try_new(
            "fixture:php-bodies",
            "fixture",
            Vec::new(),
        )?))
    })
    .serve()?;

    Ok(())
}

async fn bodies_and_headers_arrive_whole() -> TestResult {
    let project = tempfile::tempdir()?;
    std::fs::create_dir(project.path().join("public"))?;
    std::fs::write(project.path().join("public/index.php"), SCRIPT)?;
    let server = ServerBuilder::new(
        "127.0.0.1:0".parse()?,
        PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .request_timeout(Duration::from_secs(120))
            .build()?,
        vec![WorkerCommand::new(std::env::current_exe()?)?.arg("--worker")],
        TestInit,
        ServeResolver::new(project.path(), &ResolverConfig::default())?,
        || PhpAdapter,
        HostRouterConfig::new(MAX_BODY_BYTES),
    )
    .start()
    .await?;
    let address = server.local_address();

    for size in SIZES {
        let content = content(size);
        let raw = [content.as_slice()];
        let (before, after) = file_part();
        let room = MAX_BODY_BYTES.get() - before.len() - after.len();
        let upload = &content[..size.min(room)];
        let file = [before.as_bytes(), upload, after.as_bytes()];

        for (kind, parts, sent) in [
            (
                "application/octet-stream",
                raw.as_slice(),
                content.as_slice(),
            ),
            (&multipart(), file.as_slice(), upload),
        ] {
            let received = send(address, "/digest", kind, parts).await?;
            assert_eq!(
                (received.status, String::from_utf8(received.body)?),
                (200, hex(&Sha256::digest(sent))),
                "{size} bytes as {kind}"
            );
        }
        for path in ["/whole", "/flushed"] {
            let returned = send(address, path, "application/octet-stream", &raw).await?;
            assert_eq!(returned.status, 200, "{size} bytes from {path}");
            assert!(returned.body == content, "{size} bytes from {path}");
        }
    }

    let fields = send(
        address,
        "/fields?name=Zo%C3%AB",
        "application/x-www-form-urlencoded",
        &["city=Köln".as_bytes()],
    )
    .await?;
    assert_eq!(String::from_utf8(fields.body)?, "Zoë in Köln");

    let refused = exchange(
        address,
        format!(
            "PUT /digest HTTP/1.0\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES.get() + 1
        )
        .as_bytes(),
        &[],
    )
    .await?;
    assert_eq!(refused.status, 413);

    // Every byte an HTTP header value may hold, most of which are not UTF-8.
    let value: Vec<u8> = (b'!'..=b'~').chain(0x80..=0xff).collect();
    let response = exchange(
        address,
        &[
            b"GET /header HTTP/1.0\r\nHost: localhost\r\nX-Bytes: ",
            value.as_slice(),
            b"\r\n\r\n",
        ]
        .concat(),
        &[],
    )
    .await?;
    assert_eq!(String::from_utf8(response.body)?, hex(&value));
    let line = [b"x-bytes: ", value.as_slice(), b"\r\n"].concat();
    assert!(response.head.windows(line.len()).any(|part| part == line));

    server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await?;

    Ok(())
}

/// `size` bytes of every value, in a block of a prime length, so a piece that is
/// missing or in another place changes them.
fn content(size: usize) -> Vec<u8> {
    let block: Vec<u8> = (0..65_521_u32).map(|n| (n ^ (n >> 8)) as u8).collect();
    let mut content = block.repeat(size / block.len() + 1);
    content.truncate(size);

    content
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn multipart() -> String {
    format!("multipart/form-data; boundary={BOUNDARY}")
}

/// The lines before and after the content of the one file in a multipart body.
fn file_part() -> (String, String) {
    (
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"upload\"; filename=\"upload.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        ),
        format!("\r\n--{BOUNDARY}--\r\n"),
    )
}

struct Response {
    status: u16,
    head: Vec<u8>,
    body: Vec<u8>,
}

async fn send(
    address: SocketAddr,
    path: &str,
    content_type: &str,
    parts: &[&[u8]],
) -> TestResult<Response> {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    let head = format!(
        "POST {path} HTTP/1.0\r\nHost: localhost\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\n\r\n"
    );

    exchange(address, head.as_bytes(), parts).await
}

/// Sends one HTTP/1.0 request, whose response is never chunked and ends with the
/// connection.
async fn exchange(address: SocketAddr, head: &[u8], parts: &[&[u8]]) -> TestResult<Response> {
    let mut stream = TcpStream::connect(address).await?;
    stream.write_all(head).await?;
    for part in parts {
        stream.write_all(part).await?;
    }

    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("the response has no head")?
        + 4;
    let body = response.split_off(end);
    let status = std::str::from_utf8(response.get(9..12).ok_or("the response has no status")?)?;

    Ok(Response {
        status: status.parse()?,
        head: response,
        body,
    })
}
