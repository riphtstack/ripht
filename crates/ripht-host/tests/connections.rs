//! How a server limits, closes and drains its client connections.

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::Request;
use axum::routing::get;
use ripht_host::{
    Acceptor, DynamicRequest, HeldStreams, HostRouterConfig, PhpResponseEvent, PoolConfig,
    ProcessModel, ResolverConfig, RunningServer, RuntimeAdapter, RuntimeError, ServeError,
    ServeResolver, ServerBuilder, ShutdownRequest, StreamMessage, WorkerCommand, WorkerCount,
};
use serde::Serialize;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

const IDLE: Duration = Duration::from_millis(400);
const WRITE_TIMEOUT: Duration = Duration::from_millis(400);

/// The size of `/large.bin`, past what the buffers of a connection hold.
const LARGE: u64 = 8 * 1024 * 1024;

/// How late a close may be on a loaded machine.
const LATE: Duration = Duration::from_secs(3);

#[derive(Clone, Serialize)]
struct Init {
    application: &'static str,
}

#[derive(Serialize)]
struct Payload {
    path: String,
}

struct Adapter;

impl RuntimeAdapter<DynamicRequest> for Adapter {
    type Payload = Payload;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        Ok(Payload { path: request.path })
    }

    fn emit(&mut self, _event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

type Builder = ServerBuilder<Init, fn() -> Adapter, Adapter>;

fn command(marker: &Path) -> WorkerCommand {
    static FIRST_RUN: Once = Once::new();
    let program = env!("CARGO_BIN_EXE_ripht-host-smoke");

    // macOS checks a new executable on its first run, which can outlast a start limit.
    FIRST_RUN.call_once(|| {
        std::process::Command::new(program)
            .output()
            .expect("run the smoke program");
    });

    WorkerCommand::new(PathBuf::from(program))
        .expect("absolute smoke command")
        .arg("--worker")
        .arg("normal")
        .arg(marker.as_os_str())
}

/// A server with one worker on a free loopback port. `/slow` is a Rust route
/// that answers after three idle limits.
fn server(temp: &TempDir) -> Builder {
    let public = temp.path().join("public");

    std::fs::create_dir_all(&public).expect("public root");
    std::fs::write(public.join("index.php"), "<?php").expect("entry");
    std::fs::write(public.join("asset.txt"), "static").expect("asset");
    std::fs::File::create(public.join("large.bin"))
        .and_then(|file| file.set_len(LARGE))
        .expect("large asset");

    let pool = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::new(8).expect("queue"))
        .request_timeout(Duration::from_secs(30))
        .startup_timeout(Duration::from_secs(5))
        .shutdown_grace(Duration::from_secs(1))
        .process_model(ProcessModel::Exec)
        .build()
        .expect("pool config");
    let router = HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit"))
        .held_streams(HeldStreams::default());

    ServerBuilder::new(
        "127.0.0.1:0".parse().expect("listener address"),
        pool,
        vec![command(&temp.path().join("marker"))],
        Init {
            application: "http",
        },
        ServeResolver::new(temp.path(), &ResolverConfig::default()).expect("resolver"),
        (|| Adapter) as fn() -> Adapter,
        router,
    )
    .router_transform(|router: Router| {
        router.route(
            "/slow",
            get(|| async {
                tokio::time::sleep(IDLE * 3).await;

                "slow"
            }),
        )
    })
}

async fn stop(server: RunningServer) {
    server
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await
        .expect("server shutdown");
}

async fn connect(server: &RunningServer) -> TcpStream {
    TcpStream::connect(server.local_address())
        .await
        .expect("connect")
}

/// How long the server keeps an open connection from now on, and what it
/// sends meanwhile.
async fn until_closed(client: &mut TcpStream) -> (Duration, Vec<u8>) {
    let started = Instant::now();
    let mut received = Vec::new();
    let mut chunk = [0_u8; 4096];

    loop {
        let read = tokio::time::timeout(Duration::from_secs(10), client.read(&mut chunk))
            .await
            .expect("the connection stayed open");

        match read {
            Ok(0) | Err(_) => return (started.elapsed(), received),
            Ok(length) => received.extend_from_slice(&chunk[..length]),
        }
    }
}

/// Sends one request on a kept-alive connection and returns its whole answer.
async fn exchange(client: &mut TcpStream, path: &str) -> String {
    client
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .expect("request");

    answer(client).await
}

async fn answer(client: &mut TcpStream) -> String {
    let mut received = String::from_utf8(read_until(client, "\r\n\r\n").await).expect("text");
    let end = received.find("\r\n\r\n").expect("head end") + 4;
    let length = received
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |length| length.parse::<usize>().expect("length"));
    let mut rest = vec![0; end + length - received.len()];

    client.read_exact(&mut rest).await.expect("body");
    received.push_str(&String::from_utf8(rest).expect("text"));

    received
}

async fn read_until(client: &mut TcpStream, expected: &str) -> Vec<u8> {
    let mut received = Vec::new();
    let mut chunk = [0_u8; 4096];

    while !String::from_utf8_lossy(&received).contains(expected) {
        let length = tokio::time::timeout(Duration::from_secs(10), client.read(&mut chunk))
            .await
            .unwrap_or_else(|_| panic!("no {expected:?} in 10 s"))
            .expect("read");

        assert_ne!(length, 0, "the connection ended before {expected:?}");
        received.extend_from_slice(&chunk[..length]);
    }

    received
}

#[tokio::test]
async fn a_connection_that_sends_no_whole_request_is_closed() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .connection_idle_timeout(IDLE)
        .start()
        .await
        .expect("server");

    for (phase, sent) in [
        ("nothing", &b""[..]),
        ("half a request line", b"GET /asset"),
        ("half a header", b"GET /asset.txt HTTP/1.1\r\nHost: local"),
        ("half an HTTP/2 preface", b"PRI * HTTP/2.0\r\n\r\nS"),
        (
            "an HTTP/2 preface and no request",
            b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00",
        ),
    ] {
        let mut client = connect(&server).await;

        client.write_all(sent).await.expect("send");
        let (open, _) = until_closed(&mut client).await;

        assert!(
            (IDLE / 2..IDLE + LATE).contains(&open),
            "{phase}: closed after {open:?}"
        );
    }

    stop(server).await;
}

#[tokio::test]
async fn an_answered_connection_is_closed_once_idle() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .connection_idle_timeout(IDLE)
        .start()
        .await
        .expect("server");
    let mut client = connect(&server).await;

    for _ in 0..3 {
        assert!(
            exchange(&mut client, "/asset.txt")
                .await
                .ends_with("static")
        );
        tokio::time::sleep(IDLE / 2).await;
    }

    assert!(exchange(&mut client, "/slow").await.ends_with("slow"));

    let (open, received) = until_closed(&mut client).await;

    assert!((IDLE / 2..IDLE + LATE).contains(&open), "after {open:?}");
    assert_eq!(received, b"");

    stop(server).await;
}

/// Its pings are answered, and are no requests.
#[tokio::test]
async fn an_idle_http2_connection_is_closed() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .connection_idle_timeout(IDLE)
        .start()
        .await
        .expect("server");
    let (_client, mut body, connection) = http2_body(&server, "/asset.txt").await;

    assert_eq!(
        body.data().await.expect("a body").expect("data"),
        Bytes::from_static(b"static")
    );
    drop(body);

    let started = Instant::now();

    tokio::time::timeout(Duration::from_secs(10), connection)
        .await
        .expect("the connection stayed open")
        .expect("connection task")
        .expect("a clean end");

    let open = started.elapsed();

    assert!((IDLE / 2..IDLE + LATE).contains(&open), "after {open:?}");

    stop(server).await;
}

#[tokio::test]
async fn an_event_stream_is_never_idle() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .connection_idle_timeout(IDLE)
        .start()
        .await
        .expect("server");
    let mut client = connect(&server).await;

    client
        .write_all(b"GET /held/news HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    read_until(&mut client, "retry: 3000").await;
    tokio::time::sleep(IDLE * 3).await;

    assert_eq!(
        server
            .streams()
            .publish("news", StreamMessage::new("still here")),
        Ok(1)
    );
    read_until(&mut client, "still here").await;

    stop(server).await;
}

/// The body of `path`, requested on a new HTTP/2 connection whose client gives
/// the server the protocol's initial window of 64 KiB and pings it all along,
/// and the connection's task.
async fn http2_body(
    server: &RunningServer,
    path: &str,
) -> (
    h2::client::SendRequest<Bytes>,
    h2::RecvStream,
    tokio::task::JoinHandle<Result<(), h2::Error>>,
) {
    let (mut client, mut connection) = h2::client::handshake(connect(server).await)
        .await
        .expect("HTTP/2 handshake");
    let mut pings = connection.ping_pong().expect("pings");
    let connection = tokio::spawn(connection);

    tokio::spawn(async move {
        while pings.ping(h2::Ping::opaque()).await.is_ok() {
            tokio::time::sleep(IDLE / 8).await;
        }
    });

    let (response, _) = client
        .send_request(
            Request::get(format!("http://localhost{path}"))
                .body(())
                .expect("request"),
            true,
        )
        .expect("send request");
    let body = response.await.expect("response").into_body();

    (client, body, connection)
}

#[tokio::test]
async fn an_http2_client_that_takes_no_bytes_is_closed() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .write_timeout(WRITE_TIMEOUT)
        .start()
        .await
        .expect("server");
    let started = Instant::now();
    let (_client, _body, connection) = http2_body(&server, "/large.bin").await;

    let _ = tokio::time::timeout(Duration::from_secs(10), connection)
        .await
        .expect("the connection stayed open");
    let open = started.elapsed();

    assert!(
        (WRITE_TIMEOUT..WRITE_TIMEOUT + LATE).contains(&open),
        "after {open:?}"
    );

    stop(server).await;
}

#[tokio::test]
async fn an_http2_client_that_reads_slowly_gets_everything() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .write_timeout(WRITE_TIMEOUT)
        .start()
        .await
        .expect("server");
    let started = Instant::now();
    let (_client, mut body, _connection) = http2_body(&server, "/large.bin").await;
    let mut received = 0;
    let mut unreleased = 0;

    while let Some(data) = body.data().await {
        let length = data.expect("data").len();

        received += length as u64;
        unreleased += length;

        // One pause for every initial window.
        if unreleased >= 60_000 {
            tokio::time::sleep(WRITE_TIMEOUT / 20).await;
            body.flow_control()
                .release_capacity(std::mem::take(&mut unreleased))
                .expect("release capacity");
        }
    }

    assert_eq!(received, LARGE);
    assert!(started.elapsed() > WRITE_TIMEOUT * 3);

    stop(server).await;
}

/// Tells for every accepted socket whether it sends without delay.
struct NoDelayProbe(tokio::sync::mpsc::UnboundedSender<bool>);

impl Acceptor for NoDelayProbe {
    type Io = TcpStream;

    async fn accept(&self, stream: TcpStream) -> std::io::Result<Self::Io> {
        let _ = self.0.send(stream.nodelay()?);

        Ok(stream)
    }

    fn terminates_tls(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn an_accepted_socket_sends_without_delay() {
    let temp = TempDir::new().expect("tempdir");
    let (probe, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = server(&temp)
        .acceptor(NoDelayProbe(probe))
        .start()
        .await
        .expect("server");
    let mut client = connect(&server).await;

    assert!(
        exchange(&mut client, "/asset.txt")
            .await
            .ends_with("static")
    );
    assert_eq!(seen.recv().await, Some(true));

    stop(server).await;
}

#[tokio::test]
async fn an_unusable_idle_timeout_is_refused() {
    let temp = TempDir::new().expect("tempdir");

    for timeout in [Duration::ZERO, Duration::MAX] {
        let refused = server(&temp).connection_idle_timeout(timeout).start().await;

        assert!(
            matches!(refused, Err(ServeError::ConnectionIdleTimeout(refused)) if refused == timeout),
            "{timeout:?}"
        );
    }
}
