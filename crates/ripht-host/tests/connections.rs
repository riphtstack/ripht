//! How a server limits, closes and drains its client connections.

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::header::{CONNECTION, CONTENT_TYPE, UPGRADE};
use axum::http::{Method, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{any, get};
use hyper_util::rt::TokioIo;
use ripht_host::{
    Acceptor, DynamicRequest, FactSubscriber, FrameBytes, HeldStreams, HostFact, HostRouterConfig,
    PhpResponseEvent, PoolConfig, ProcessModel, RequestOutcome, ResolverConfig, RunningServer,
    RuntimeAdapter, RuntimeError, ServeError, ServeResolver, ServerBuilder, ServerListener,
    ShutdownPhase, ShutdownRequest, StreamMessage, WorkerCount,
};
use serde::Serialize;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_stream::StreamExt;
use tower::ServiceExt;
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context as LayerContext, Layer, SubscriberExt};

#[path = "support/smoke_worker.rs"]
mod smoke_worker;

use smoke_worker::smoke_worker;

const IDLE: Duration = Duration::from_millis(400);
const WRITE_TIMEOUT: Duration = Duration::from_millis(400);

const SLOW: &[u8] = b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n";

/// The size of `/large.bin`, past what the buffers of a connection hold.
const LARGE: u64 = 8 * 1024 * 1024;

/// How late a close may be on a loaded machine.
const LATE: Duration = Duration::from_secs(8);

#[derive(Clone, Serialize)]
struct Init {
    application: &'static str,
}

#[derive(Serialize)]
struct Payload {
    path: String,
}

impl FrameBytes for Payload {}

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

type Builder<L = ()> = ServerBuilder<Init, fn() -> Adapter, Adapter, L>;

/// The events a test's own thread logs, each as its level, target, fields and
/// message.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<(String, String)>>>);

impl Events {
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        tracing::subscriber::set_default(tracing_subscriber::registry().with(self.clone()))
    }

    fn logged(&self, name: &str) -> Vec<String> {
        self.0
            .lock()
            .expect("events")
            .iter()
            .filter(|(event, _)| event == name)
            .map(|(_, line)| line.clone())
            .collect()
    }
}

impl<S: tracing::Subscriber> Layer<S> for Events {
    fn on_event(&self, event: &tracing::Event<'_>, _: LayerContext<'_, S>) {
        #[derive(Default)]
        struct Fields {
            event: String,
            message: String,
            others: String,
        }

        impl Visit for Fields {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                match field.name() {
                    "event" => self.event = format!("{value:?}").replace('"', ""),
                    "message" => self.message = format!("{value:?}"),
                    name => self.others += &format!("{name}={value:?} "),
                }
            }
        }

        let mut fields = Fields::default();
        let metadata = event.metadata();

        event.record(&mut fields);

        let line = format!(
            "{} {} {}{}",
            metadata.level(),
            metadata.target(),
            fields.others,
            fields.message
        );

        self.0.lock().expect("events").push((fields.event, line));
    }
}

/// A server on a free loopback port.
fn server(temp: &TempDir) -> Builder<ServerListener> {
    php(temp).bind("127.0.0.1:0".parse().expect("listener address"))
}

/// PHP with one worker. Its Rust routes are:
///
/// - `/slow` responds after three idle limits.
/// - `/whole` returns what `/large.bin` does, in one piece.
/// - `/events` is an event stream that sends one event and never ends.
/// - `/two-events` is one that ends with its second event, once the test has
///   called [`resume`].
/// - `/upgrade` upgrades its connection, or over HTTP/2 its stream, which echoes
///   one byte and ends.
fn php(temp: &TempDir) -> Builder {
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
        .shutdown_grace(Duration::from_secs(20))
        .process_model(ProcessModel::Exec)
        .build()
        .expect("pool config");
    let router = HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("body limit"))
        .held_streams(HeldStreams::default());
    let resumed = resumed(temp);

    ServerBuilder::unbound(
        pool,
        vec![smoke_worker("normal", &temp.path().join("marker"))],
        Init {
            application: "http",
        },
        ServeResolver::new(temp.path(), &ResolverConfig::default()).expect("resolver"),
        (|| Adapter) as fn() -> Adapter,
        router,
    )
    .router_transform(move |router: Router| {
        router
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(IDLE * 3).await;

                    "slow"
                }),
            )
            .route("/whole", get(|| async { vec![0; LARGE as usize] }))
            .route("/events", get(events))
            .route("/two-events", get(move || two_events(resumed)))
            .route("/upgrade", any(echo_one_byte))
    })
}

async fn events() -> impl IntoResponse {
    let first = tokio_stream::once(Ok::<_, std::convert::Infallible>("data: first\n\n"));

    (
        [(CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(first.chain(tokio_stream::pending())),
    )
}

async fn two_events(resumed: PathBuf) -> impl IntoResponse {
    let first = tokio_stream::once("data: first\n\n");
    let second = tokio_stream::once(resumed).then(|resumed| async move {
        while !resumed.exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        "data: second\n\n"
    });
    let events = first.chain(second).map(Ok::<_, std::convert::Infallible>);

    (
        [(CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(events),
    )
}

/// The file the worker's `/sse-barrier` waits for.
fn resumed(temp: &TempDir) -> PathBuf {
    temp.path().join("marker.continue")
}

async fn echo_one_byte(request: Request<Body>) -> impl IntoResponse {
    let accepted = if request.method() == Method::CONNECT {
        StatusCode::OK.into_response()
    } else {
        (
            StatusCode::SWITCHING_PROTOCOLS,
            [(CONNECTION, "upgrade"), (UPGRADE, "echo")],
        )
            .into_response()
    };
    let upgrade = hyper::upgrade::on(request);

    tokio::spawn(async move {
        let mut client = TokioIo::new(upgrade.await.expect("upgraded connection"));
        let byte = client.read_u8().await.expect("a byte");

        client.write_u8(byte).await.expect("echo");
    });

    accepted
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

/// What the server sends until it closes the connection.
async fn until_closed(client: &mut TcpStream) -> Vec<u8> {
    let mut received = Vec::new();
    let mut chunk = [0_u8; 4096];

    loop {
        let read = tokio::time::timeout(Duration::from_secs(10), client.read(&mut chunk))
            .await
            .expect("the connection stayed open");

        match read {
            Ok(0) | Err(_) => return received,
            Ok(length) => received.extend_from_slice(&chunk[..length]),
        }
    }
}

/// Sends one request on a kept-alive connection and returns its whole response.
async fn exchange(client: &mut TcpStream, path: &str) -> String {
    client
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .expect("request");

    read_response(client).await
}

async fn read_response(client: &mut TcpStream) -> String {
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

    let closes_after = async |phase: &str, sent: &[u8]| {
        let started = Instant::now();
        let mut client = connect(&server).await;

        client.write_all(sent).await.expect("send");
        until_closed(&mut client).await;

        let open = started.elapsed();

        assert!(
            (IDLE..IDLE + LATE).contains(&open),
            "{phase}: closed after {open:?}"
        );
    };

    tokio::join!(
        closes_after("nothing", b""),
        closes_after("half a request line", b"GET /asset"),
        closes_after("half a header", b"GET /asset.txt HTTP/1.1\r\nHost: local"),
        closes_after("half an HTTP/2 preface", b"PRI * HTTP/2.0\r\n\r\nS"),
        closes_after(
            "an HTTP/2 preface and no request",
            b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00",
        ),
    );

    stop(server).await;
}

/// The write limit, which is shorter, does not run while it is idle.
#[tokio::test]
async fn an_answered_connection_is_closed_once_idle() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .connection_idle_timeout(IDLE * 2)
        .write_timeout(IDLE)
        .start()
        .await
        .expect("server");
    let mut client = connect(&server).await;
    let started = Instant::now();

    assert!(exchange(&mut client, "/slow").await.ends_with("slow"));
    assert_eq!(until_closed(&mut client).await, b"");

    let open = started.elapsed();

    assert!((IDLE * 5..IDLE * 5 + LATE).contains(&open), "{open:?}");

    stop(server).await;
}

/// Its pings receive responses, and are no requests.
#[tokio::test]
async fn an_idle_http2_connection_is_closed() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .connection_idle_timeout(IDLE)
        .start()
        .await
        .expect("server");
    let started = Instant::now();
    let (_client, mut body, connection) = http2_body(&server, "/asset.txt").await;

    assert_eq!(
        body.data().await.expect("a body").expect("data"),
        Bytes::from_static(b"static")
    );
    drop(body);
    tokio::time::timeout(Duration::from_secs(10), connection)
        .await
        .expect("the connection stayed open")
        .expect("connection task")
        .expect("a clean end");

    let open = started.elapsed();

    assert!((IDLE..IDLE + LATE).contains(&open), "after {open:?}");

    stop(server).await;
}

/// The start of an HTTP/2 connection whose client gives its responses no room.
fn http2_start() -> Vec<u8> {
    const INITIAL_WINDOW_OF_ZERO: [u8; 6] = [0, 4, 0, 0, 0, 0];

    [
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
        frame(0x4, 0, 0, &INITIAL_WINDOW_OF_ZERO).as_slice(),
    ]
    .concat()
}

/// A request for `path` on the first stream of an HTTP/2 connection.
fn http2_get(path: &str) -> Vec<u8> {
    const END_OF_REQUEST: u8 = 0x1 | 0x4;
    const HOST: &[u8] = b"localhost";
    let text = |name: u8, value: &[u8]| [&[name, value.len() as u8], value].concat();
    let (method_get, scheme_http) = (0x82, 0x86);
    let fields = [
        vec![method_get, scheme_http],
        text(0x4, path.as_bytes()),
        text(0x1, HOST),
    ];

    frame(0x1, END_OF_REQUEST, 1, &fields.concat())
}

fn frame(kind: u8, flags: u8, stream: u8, payload: &[u8]) -> Vec<u8> {
    let head = [0, 0, payload.len() as u8, kind, flags, 0, 0, 0, stream];

    [&head, payload].concat()
}

/// The server responds to them, whether or not its client takes anything else.
#[tokio::test]
async fn pings_keep_no_http2_connection_open() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .connection_idle_timeout(IDLE)
        .write_timeout(WRITE_TIMEOUT)
        .start()
        .await
        .expect("server");
    let pings = frame(0x6, 0, 0, b"any data").repeat(4);
    let download = http2_get("/large.bin");

    let closes = async |phase: &str, request: &[u8]| {
        let mut client = connect(&server).await;

        client.write_all(&http2_start()).await.expect("send");
        client.write_all(request).await.expect("send");
        tokio::time::timeout(IDLE + LATE, async {
            while client.write_all(&pings).await.is_ok() {
                tokio::time::sleep(IDLE / 8).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("a connection {phase} stayed open"));
    };

    tokio::join!(
        closes("without a request", b""),
        closes("with a response it takes nothing of", &download,),
    );

    stop(server).await;
}

/// Opens a WebSocket on an HTTP/2 connection, as its client sees it.
async fn http2_websocket(
    client: &mut h2::client::SendRequest<Bytes>,
) -> (h2::SendStream<Bytes>, h2::RecvStream) {
    let mut request = Request::connect("http://localhost/upgrade")
        .body(())
        .expect("request");

    request
        .extensions_mut()
        .insert(h2::ext::Protocol::from_static("websocket"));

    let (response, sending) = client.send_request(request, false).expect("send request");
    let response = response.await.expect("response");

    assert_eq!(response.status(), StatusCode::OK);
    (sending, response.into_body())
}

#[tokio::test]
async fn an_http2_connection_ends_with_its_last_websocket() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .connection_idle_timeout(IDLE)
        .write_timeout(WRITE_TIMEOUT)
        .start()
        .await
        .expect("server");
    let (mut client, body, mut connection) = http2_body(&server, "/asset.txt").await;

    drop(body);

    let (mut sending, mut receiving) = http2_websocket(&mut client).await;

    assert!(
        tokio::time::timeout(IDLE * 3, &mut connection)
            .await
            .is_err(),
        "the connection ended with its WebSocket open"
    );
    sending
        .send_data(Bytes::from_static(b"x"), false)
        .expect("a byte to echo");
    assert_eq!(
        receiving.data().await.expect("an echo").expect("data"),
        Bytes::from_static(b"x")
    );
    drop((sending, receiving));
    tokio::time::timeout(LATE, connection)
        .await
        .expect("the connection outlived its WebSocket")
        .expect("connection task")
        .expect("a clean end");

    stop(server).await;
}

#[tokio::test]
async fn php_and_files_refuse_connect() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let (mut client, _body, _connection) = http2_body(&server, "/asset.txt").await;

    for (path, allowed) in [
        ("/", "GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS"),
        ("/asset.txt", "GET, HEAD"),
    ] {
        let request = Request::connect(format!("http://localhost{path}"))
            .extension(h2::ext::Protocol::from_static("websocket"))
            .body(())
            .expect("request");
        let (response, _) = client.send_request(request, false).expect("send request");
        let response = response.await.expect("response");

        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(response.headers()["allow"], allowed, "{path}");
    }

    let mut client = connect(&server).await;

    client
        .write_all(b"CONNECT localhost:80 HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");

    let refused = read_response(&mut client).await;

    assert!(refused.starts_with("HTTP/1.1 405 "), "{refused}");
    assert!(
        exchange(&mut client, "/asset.txt")
            .await
            .ends_with("static")
    );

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

/// The idle limit, which the server waits for until the request, is far longer.
#[tokio::test]
async fn an_http2_client_that_takes_no_bytes_of_a_later_request_is_closed() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .write_timeout(WRITE_TIMEOUT)
        .start()
        .await
        .expect("server");
    let mut client = connect(&server).await;

    client.write_all(&http2_start()).await.expect("send");
    tokio::time::sleep(WRITE_TIMEOUT / 2).await;
    client
        .write_all(&http2_get("/large.bin"))
        .await
        .expect("request");
    until_closed(&mut client).await;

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

    let gets_everything = async |path: &str| {
        let started = Instant::now();
        let (_client, body, _connection) = http2_body(&server, path).await;

        assert_eq!(read_slowly(body).await, LARGE, "{path}");
        assert!(started.elapsed() > WRITE_TIMEOUT * 3);
    };

    tokio::join!(gets_everything("/large.bin"), gets_everything("/whole"));

    stop(server).await;
}

/// Reads a body with a pause for every initial window, and returns its length.
async fn read_slowly(mut body: h2::RecvStream) -> u64 {
    let mut received = 0;
    let mut unreleased = 0;

    while let Some(data) = body.data().await {
        let length = data.expect("data").len();

        received += length as u64;
        unreleased += length;

        if unreleased >= 60_000 {
            tokio::time::sleep(WRITE_TIMEOUT / 20).await;
            body.flow_control()
                .release_capacity(std::mem::take(&mut unreleased))
                .expect("release capacity");
        }
    }

    received
}

/// Whether the server has closed the connection, which sent nothing more.
fn is_closed(client: &TcpStream) -> bool {
    !matches!(
        client.try_read(&mut [0; 1]),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    )
}

fn places(count: usize) -> NonZeroUsize {
    NonZeroUsize::new(count).expect("a place")
}

#[tokio::test]
async fn the_connection_idle_longest_makes_room() {
    let events = Events::default();
    let _logging = events.capture();
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .max_connections(places(3))
        .start()
        .await
        .expect("server");
    let mut clients = Vec::new();

    for _ in 0..3 {
        let mut client = connect(&server).await;

        exchange(&mut client, "/asset.txt").await;
        clients.push(client);
    }

    // The second one is idle longest now.
    exchange(&mut clients[0], "/asset.txt").await;

    let mut newcomer = connect(&server).await;

    assert!(
        exchange(&mut newcomer, "/asset.txt")
            .await
            .ends_with("static")
    );
    assert_eq!(
        clients.iter().map(is_closed).collect::<Vec<_>>(),
        [false, true, false]
    );

    let mut another = connect(&server).await;

    exchange(&mut another, "/asset.txt").await;
    assert_eq!(
        clients.iter().map(is_closed).collect::<Vec<_>>(),
        [false, true, true]
    );
    assert_eq!(
        events.logged("connection.limit_reached"),
        ["WARN ripht::server limit=3 \
             connection limit reached; closing idle connections to make room"],
        "one warning for both"
    );

    stop(server).await;
}

#[tokio::test]
async fn a_new_connection_waits_while_none_is_idle() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .max_connections(places(1))
        .start()
        .await
        .expect("server");
    let mut busy = connect(&server).await;

    busy.write_all(SLOW).await.expect("request");

    let mut waiting = connect(&server).await;
    let (first, second) = tokio::join!(
        async { (read_response(&mut busy).await, Instant::now()) },
        async { (exchange(&mut waiting, "/asset.txt").await, Instant::now()) }
    );

    assert!(first.0.ends_with("slow"), "{}", first.0);
    assert!(second.0.ends_with("static"), "{}", second.0);
    assert!(first.1 < second.1, "responded while no place was free");

    stop(server).await;
}

/// The server often sees the next connection before it has read the request.
#[tokio::test]
async fn a_new_connection_is_not_closed_before_its_request_is_read() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .max_connections(places(1))
        .start()
        .await
        .expect("server");

    for _ in 0..20 {
        let mut first = connect(&server).await;
        let mut second = connect(&server).await;
        let (first, second) = tokio::join!(
            exchange(&mut first, "/asset.txt"),
            exchange(&mut second, "/asset.txt")
        );

        assert!(first.ends_with("static"), "{first}");
        assert!(second.ends_with("static"), "{second}");
    }

    stop(server).await;
}

/// It counts as idle, but its first request may be on its way.
#[tokio::test]
async fn a_client_that_is_sending_its_first_request_is_not_closed_to_make_room() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .max_connections(places(1))
        .start()
        .await
        .expect("server");
    let mut first = connect(&server).await;

    first
        .write_all(b"GET /asset.txt HTTP/1.1\r\n")
        .await
        .expect("half a request");

    let mut second = connect(&server).await;
    let (first, second) = tokio::join!(
        async {
            tokio::time::sleep(IDLE * 3 / 4).await;
            first
                .write_all(b"Host: localhost\r\n\r\n")
                .await
                .expect("the other half");
            read_response(&mut first).await
        },
        exchange(&mut second, "/asset.txt")
    );

    assert!(first.ends_with("static"), "{first}");
    assert!(second.ends_with("static"), "{second}");

    stop(server).await;
}

#[tokio::test]
async fn an_upgraded_connection_keeps_its_place() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .max_connections(places(1))
        .start()
        .await
        .expect("server");
    let mut upgraded = connect(&server).await;

    upgraded
        .write_all(b"GET /upgrade HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: echo\r\n\r\n")
        .await
        .expect("request");

    let head = read_until(&mut upgraded, "\r\n\r\n").await;

    assert!(head.starts_with(b"HTTP/1.1 101"));

    let mut waiting = connect(&server).await;

    waiting
        .write_all(b"GET /asset.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    tokio::time::sleep(IDLE * 3).await;
    assert_eq!(
        waiting.try_read(&mut [0; 1]).map_err(|error| error.kind()),
        Err(std::io::ErrorKind::WouldBlock),
        "responded without a place"
    );

    upgraded.write_all(b"x").await.expect("a byte to echo");
    assert_eq!(read_until(&mut upgraded, "x").await, b"x");
    assert!(read_response(&mut waiting).await.ends_with("static"));

    stop(server).await;
}

#[cfg(unix)]
#[test]
fn a_server_without_open_files_keeps_responding() {
    run_alone("exhausted_open_files");
}

/// Runs an ignored test of this file in a process of its own, whose limit of
/// open files it changes.
#[cfg(unix)]
fn run_alone(test: &str) {
    let output = std::process::Command::new(std::env::current_exe().expect("test program"))
        .args(["--exact", test, "--ignored", "--nocapture"])
        .output()
        .expect("run the test");

    assert!(
        output.status.success(),
        "{}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "run by a_server_without_open_files_keeps_responding"]
async fn exhausted_open_files() {
    set_open_file_limit(256, 256);

    let events = Events::default();
    let _logging = events.capture();
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let mut idle_longest = connect(&server).await;
    let mut spare = connect(&server).await;
    let mut other = connect(&server).await;

    exchange(&mut idle_longest, "/asset.txt").await;
    exchange(&mut spare, "/asset.txt").await;
    exchange(&mut other, "/asset.txt").await;

    let mut files = Vec::new();

    take_all_files_but_one(&mut files);
    assert!(ask_until_responded(&server).await.ends_with("slow"));
    assert!(is_closed(&idle_longest));
    // Linux reports a missing file even when no client waits for one, which
    // closes the spare one too.
    assert!(!is_closed(&other));
    drop(spare);

    // No connection is idle until this one has its response.
    other.write_all(SLOW).await.expect("request");
    take_all_files_but_one(&mut files);

    let before = processor_time();

    assert!(ask_until_responded(&server).await.ends_with("slow"));

    let spent = processor_time() - before;

    assert!(spent < IDLE / 4, "waiting took {spent:?} of processor time");
    assert!(read_response(&mut other).await.ends_with("slow"));
    assert_eq!(
        events.logged("connection.accept_failed"),
        [
            "WARN ripht::server error=Too many open files (os error 24) \
          could not accept a connection"
        ],
        "one warning for both"
    );

    drop(files);
    stop(server).await;
}

/// Leaves this process one more file, which the next client takes.
#[cfg(unix)]
fn take_all_files_but_one(files: &mut Vec<std::fs::File>) {
    while let Ok(file) = std::fs::File::open("/dev/null") {
        files.push(file);
    }

    files.pop();
}

/// The response to `/slow` on a new connection. macOS closes a connection it has
/// no file for, and its client tries again.
#[cfg(unix)]
async fn ask_until_responded(server: &RunningServer) -> String {
    loop {
        let mut client = connect(server).await;
        let _ = client.write_all(SLOW).await;

        if matches!(client.peek(&mut [0; 1]).await, Ok(1)) {
            return read_response(&mut client).await;
        }

        drop(client);
        tokio::time::sleep(IDLE / 8).await;
    }
}

#[cfg(unix)]
#[test]
fn a_server_gets_the_open_files_its_connections_need() {
    run_alone("open_files_for_connections");
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "run by a_server_gets_the_open_files_its_connections_need"]
async fn open_files_for_connections() {
    let events = Events::default();
    let _logging = events.capture();
    let temp = TempDir::new().expect("tempdir");

    set_open_file_limit(200, 1000);

    let roomy = server(&temp)
        .max_connections(places(100))
        .start()
        .await
        .expect("server");

    // On Linux, reading process information raises it further.
    assert!(open_file_limit() >= 3 * 100 + 256);
    assert!(events.logged("connection.limit_lowered").is_empty());
    stop(roomy).await;

    set_open_file_limit(200, 300);

    let tight = server(&temp)
        .max_connections(places(100))
        .start()
        .await
        .expect("server");

    assert_eq!(open_file_limit(), 300);
    assert_eq!(
        events.logged("connection.limit_lowered"),
        ["WARN ripht::server configured=100 limit=75 open_files=300 \
          open-file limit allows only 75 connections (configured 100)"]
    );

    let mut clients = Vec::new();

    for _ in 0..76 {
        let mut client = connect(&tight).await;

        exchange(&mut client, "/asset.txt").await;
        clients.push(client);
    }

    assert_eq!(clients.iter().filter(|client| is_closed(client)).count(), 1);
    drop(clients);
    stop(tight).await;

    // Room for 10,000 held streams besides the 1,024 connections.
    stop(server(&temp).start().await.expect("server")).await;
    assert_eq!(
        events.logged("connection.limit_lowered")[1],
        "WARN ripht::server configured=11024 limit=75 open_files=300 \
          open-file limit allows only 75 connections (configured 11024)"
    );
}

#[cfg(unix)]
fn open_file_limit() -> libc::rlim_t {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };

    // SAFETY: `limit` is a live, writable `rlimit`.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) },
        0
    );

    limit.rlim_cur
}

#[cfg(unix)]
fn set_open_file_limit(soft: libc::rlim_t, hard: libc::rlim_t) {
    let limit = libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    };

    // SAFETY: `limit` is a live `rlimit`.
    assert_eq!(
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) },
        0
    );
}

/// The processor time this program has used.
#[cfg(unix)]
fn processor_time() -> Duration {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();

    // SAFETY: `usage` is a live, writable `rusage`.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
        0
    );

    // SAFETY: the call filled it.
    let usage = unsafe { usage.assume_init() };

    [usage.ru_utime, usage.ru_stime]
        .into_iter()
        .map(|time| {
            Duration::from_secs(time.tv_sec as u64) + Duration::from_micros(time.tv_usec as u64)
        })
        .sum()
}

/// Begins a stop that gives what is under way 20 seconds.
fn drain() -> ShutdownRequest {
    ShutdownRequest::graceful()
        .drain(Duration::from_secs(20))
        .deadline(Duration::from_secs(20))
        .reason("test")
        .build()
        .expect("shutdown request")
}

/// Uploads the first half of a body to PHP and leaves the rest to send.
async fn begin_upload(client: &mut TcpStream) {
    client
        .write_all(b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nfirst")
        .await
        .expect("half an upload");
}

/// The path, status and outcome of each PHP and static request of a stopped
/// server, and whether its client left.
fn records(mut facts: FactSubscriber) -> Vec<String> {
    let mut records = Vec::new();

    while let Ok(fact) = facts.try_receive() {
        if let HostFact::RequestCompleted(request) = fact {
            let left = if request.client_closed {
                ", client left"
            } else {
                ""
            };

            records.push(format!(
                "{} {} {}{left}",
                request.path, request.status_code, request.outcome
            ));
        }
    }

    records.sort();
    records
}

#[tokio::test]
async fn a_graceful_stop_answers_every_request_that_began() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let facts = server.control().subscribe_facts();
    let mut idle = connect(&server).await;
    let mut upload = connect(&server).await;
    let mut download = connect(&server).await;
    let mut slow = connect(&server).await;

    exchange(&mut idle, "/asset.txt").await;
    begin_upload(&mut upload).await;
    download
        .write_all(b"GET /large.bin HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    read_until(&mut download, "\r\n\r\n").await;
    slow.write_all(SLOW).await.expect("request");
    tokio::time::sleep(IDLE / 4).await;

    let address = server.local_address();
    let stopping = tokio::spawn(server.shutdown(drain()));

    until_closed(&mut idle).await;
    assert!(TcpStream::connect(address).await.is_err());

    let responded = read_response(&mut slow).await;

    assert!(responded.contains("connection: close"), "{responded}");
    assert!(responded.ends_with("slow"), "{responded}");
    upload.write_all(b" half").await.expect("the other half");
    assert!(
        read_response(&mut upload)
            .await
            .ends_with("generation-1:/upload")
    );
    assert!(!stopping.is_finished(), "stopped before the download ended");

    let rest = until_closed(&mut download).await;

    assert!(rest.len() as u64 > LARGE - 8192, "got {} bytes", rest.len());

    let stopped = stopping.await.expect("task").expect("shutdown").snapshot;

    assert_eq!(stopped.reason.as_deref(), Some("test"));
    assert_eq!(stopped.soft_deadline, Some(Duration::from_secs(20)));
    assert_eq!(stopped.hard_deadline, Some(Duration::from_secs(20)));
    assert_eq!(
        records(facts),
        [
            "/asset.txt 200 completed",
            "/large.bin 200 completed",
            "/upload 200 completed",
        ]
    );
}

/// A client that asks for `path` over HTTP/2 with room for all of it, on a
/// socket that holds little.
async fn http2_download(server: &RunningServer, path: &str) -> TcpStream {
    const ROOM: [u8; 4] = (16_u32 * 1024 * 1024).to_be_bytes();

    let socket = tokio::net::TcpSocket::new_v4().expect("socket");

    socket.set_recv_buffer_size(64 * 1024).expect("buffer size");

    let mut client = socket
        .connect(server.local_address())
        .await
        .expect("connect");
    let start = [
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec(),
        frame(0x4, 0, 0, &[&[0, 4], &ROOM[..]].concat()),
        frame(0x8, 0, 0, &ROOM),
        http2_get(path),
    ];

    client.write_all(&start.concat()).await.expect("request");
    client.readable().await.expect("the first bytes");
    client
}

/// Reads until the server ends the connection, with a `pause` and room for more
/// after every 64 KiB. Returns the length of the first stream's body and whether
/// its end arrived.
async fn read_http2(client: &mut TcpStream, pause: Duration) -> (u64, bool) {
    const DATA: u8 = 0x0;
    const PING: u8 = 0x6;
    const WINDOW_UPDATE: u8 = 0x8;
    const END_STREAM_OR_ACK: u8 = 0x1;

    let mut received = 0;
    let mut ended = false;
    let mut unreleased = 0_u32;
    let mut head = [0; 9];

    while client.read_exact(&mut head).await.is_ok() {
        let [_, high, low, kind, flags, .., stream] = head;
        let mut payload = vec![0; usize::from(u16::from_be_bytes([high, low]))];

        if client.read_exact(&mut payload).await.is_err() {
            break;
        }
        // The server may be gone by the time it receives a response.
        if kind == PING && flags & END_STREAM_OR_ACK == 0 {
            let _ = client
                .write_all(&frame(PING, END_STREAM_OR_ACK, 0, &payload))
                .await;
        }
        if kind != DATA {
            continue;
        }
        if stream == 1 {
            received += payload.len() as u64;
            ended |= flags & END_STREAM_OR_ACK != 0;
        }

        unreleased += payload.len() as u32;

        if unreleased >= 64 * 1024 {
            tokio::time::sleep(pause).await;

            let _ = client
                .write_all(&frame(WINDOW_UPDATE, 0, 0, &unreleased.to_be_bytes()))
                .await;

            unreleased = 0;
        }
    }

    (received, ended)
}

/// The server is done with the response while the end of it still waits in the
/// system's buffers, and the client goes on sending as it reads.
#[tokio::test]
async fn a_graceful_stop_sends_the_end_of_an_http2_response() {
    let temp = TempDir::new().expect("tempdir");

    let download = async |beside_events: bool, pause: Duration| {
        let server = server(&temp).start().await.expect("server");
        let mut client = http2_download(&server, "/large.bin").await;

        if beside_events {
            let mut events = http2_get("/events");

            events[8] = 3;
            client.write_all(&events).await.expect("second request");
            tokio::time::sleep(IDLE / 4).await;
        }

        let (stopped, response) = tokio::join!(server.shutdown(drain()), async {
            let response = read_http2(&mut client, pause).await;

            drop(client);
            response
        });

        stopped.expect("shutdown");
        assert_eq!(response, (LARGE, true), "beside events: {beside_events}");
    };

    tokio::join!(
        download(false, Duration::from_millis(5)),
        download(true, Duration::from_millis(40)),
    );
}

#[tokio::test]
async fn a_connection_whose_client_does_not_close_it_gives_its_place_back() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .max_connections(places(1))
        .start()
        .await
        .expect("server");
    let mut client = http2_download(&server, "/asset.txt").await;
    let mut next = connect(&server).await;
    let started = Instant::now();

    let (response, _) = tokio::join!(
        read_http2(&mut client, Duration::ZERO),
        exchange(&mut next, "/asset.txt"),
    );

    assert_eq!(response, (6, true));
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the next client waited {:?}",
        started.elapsed()
    );

    stop(server).await;
}

#[tokio::test]
async fn a_graceful_stop_reads_the_request_of_a_new_connection() {
    let temp = TempDir::new().expect("tempdir");

    for _ in 0..5 {
        let (probe, mut accepted) = tokio::sync::mpsc::unbounded_channel();
        let server = server(&temp)
            .acceptor(NoDelayProbe(probe))
            .start()
            .await
            .expect("server");
        let mut client = connect(&server).await;

        accepted.recv().await.expect("accepted");
        client
            .write_all(b"GET /asset.txt HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("request");

        let (stopped, response) =
            tokio::join!(server.shutdown(drain()), read_response(&mut client));

        stopped.expect("shutdown");
        assert!(response.ends_with("static"), "{response}");
    }
}

#[tokio::test]
async fn a_graceful_stop_responds_to_a_first_request_that_is_half_sent() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let mut client = connect(&server).await;

    client
        .write_all(b"GET /asset.txt HTTP/1.1\r\n")
        .await
        .expect("half a request");
    tokio::time::sleep(IDLE / 2).await;

    let (stopped, response) = tokio::join!(server.shutdown(drain()), async {
        tokio::time::sleep(IDLE / 2).await;
        client
            .write_all(b"Host: localhost\r\n\r\n")
            .await
            .expect("the other half");
        read_response(&mut client).await
    });

    stopped.expect("shutdown");
    assert!(response.ends_with("static"), "{response}");
}

#[tokio::test]
async fn an_http2_client_without_a_request_is_told_to_send_none() {
    const GOAWAY: u8 = 0x7;

    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let mut client = connect(&server).await;

    client.write_all(&http2_start()).await.expect("send");
    // The server's settings.
    client.peek(&mut [0; 1]).await.expect("a response");

    let (stopped, received) = tokio::join!(server.shutdown(drain()), until_closed(&mut client));

    stopped.expect("shutdown");

    let mut frames = received.as_slice();
    let mut kinds = Vec::new();

    while let [_, high, low, kind, ..] = *frames {
        kinds.push(kind);
        frames = &frames[9 + usize::from(u16::from_be_bytes([high, low]))..];
    }

    assert!(kinds.contains(&GOAWAY), "{kinds:?}");
}

/// Their clients connect again by themselves.
#[tokio::test]
async fn a_graceful_stop_waits_for_no_event_stream() {
    let temp = TempDir::new().expect("tempdir");

    for http2 in [false, true] {
        let server = server(&temp).start().await.expect("server");
        let facts = server.control().subscribe_facts();
        let mut http1_streams = Vec::new();
        let mut http2_streams = Vec::new();

        // This script ends once it learns that its client left.
        for path in ["/sse-disconnect", "/events"] {
            if http2 {
                let mut stream = http2_body(&server, path).await;

                stream.1.data().await.expect("an event").expect("data");
                http2_streams.push(stream);
            } else {
                let mut client = connect(&server).await;

                client
                    .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                    .await
                    .expect("request");
                read_until(&mut client, "data: first").await;
                http1_streams.push(client);
            }
        }

        tokio::time::timeout(LATE, server.shutdown(drain()))
            .await
            .unwrap_or_else(|_| panic!("the stop waited, HTTP/2: {http2}"))
            .expect("shutdown");
        assert_eq!(records(facts), ["/sse-disconnect 200 canceled"]);
    }
}

/// A stream of PHP, one of a Rust route, and one the server holds for PHP, which
/// the stop ends.
#[tokio::test]
async fn an_event_stream_that_ends_during_a_stop_is_whole() {
    for (path, event) in [
        ("/sse-barrier", "data: first"),
        ("/two-events", "data: first"),
        ("/held/news", "retry: 3000"),
    ] {
        let temp = TempDir::new().expect("tempdir");
        let server = server(&temp).start().await.expect("server");
        let mut client = connect(&server).await;

        client
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .expect("request");
        read_until(&mut client, event).await;
        server
            .control()
            .request_shutdown(drain())
            .await
            .expect("the stop begins");
        std::fs::write(resumed(&temp), "").expect("the script goes on");

        let received = String::from_utf8(until_closed(&mut client).await).expect("text");
        assert!(received.ends_with("0\r\n\r\n"), "{path}: {received:?}");
        server.wait().await.expect("shutdown");
    }
}

/// A second Ctrl-C can arrive just as the server has stopped.
#[tokio::test]
async fn a_stopped_server_accepts_another_stop() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let control = server.control();
    let stopped = server.shutdown(drain()).await.expect("shutdown");

    let again = control
        .request_shutdown(ShutdownRequest::forced(None))
        .await
        .expect("no error");

    assert_eq!(stopped.snapshot.phase, ShutdownPhase::Stopped);
    assert_eq!(again.phase, ShutdownPhase::Stopped);
}

#[tokio::test]
async fn a_graceful_stop_waits_for_no_websocket() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let mut http1 = connect(&server).await;
    let (mut http2, _body, _connection) = http2_body(&server, "/asset.txt").await;

    http1
        .write_all(b"GET /upgrade HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: echo\r\n\r\n")
        .await
        .expect("request");
    read_until(&mut http1, "\r\n\r\n").await;

    let _websocket = http2_websocket(&mut http2).await;

    tokio::time::timeout(LATE, server.shutdown(drain()))
        .await
        .expect("the stop waited for a WebSocket")
        .expect("shutdown");
}

/// All three share one HTTP/2 connection.
#[tokio::test]
async fn a_download_beside_an_event_stream_and_a_websocket_is_finished() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let (mut client, mut events, _connection) = http2_body(&server, "/events").await;

    events.data().await.expect("an event").expect("data");

    let _websocket = http2_websocket(&mut client).await;
    let request = Request::get("http://localhost/large.bin")
        .body(())
        .expect("request");
    let (download, _) = client.send_request(request, true).expect("send request");
    let download = download.await.expect("response").into_body();
    let started = Instant::now();
    let (stopped, received) = tokio::join!(server.shutdown(drain()), read_slowly(download));

    stopped.expect("shutdown");
    assert_eq!(received, LARGE);
    // Longer than an event stream alone would last.
    assert!(started.elapsed() > Duration::from_secs(2));
}

/// The upload no longer needs a worker, so nothing is left to wait for.
#[tokio::test]
async fn a_graceful_stop_ends_when_the_last_upload_is_given_up() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let mut upload = connect(&server).await;

    begin_upload(&mut upload).await;
    tokio::time::sleep(IDLE / 4).await;

    let stopping = tokio::spawn(server.shutdown(drain()));

    tokio::time::sleep(IDLE / 4).await;
    assert!(!stopping.is_finished());
    drop(upload);
    tokio::time::timeout(LATE, stopping)
        .await
        .expect("the stop waited for a client that left")
        .expect("task")
        .expect("shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_once_every_request_is_recorded() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let facts = server.control().subscribe_facts();
    let mut downloads = Vec::new();

    for _ in 0..100 {
        downloads.push(http2_body(&server, "/large.bin").await);
    }

    server
        .shutdown(ShutdownRequest::forced(None))
        .await
        .expect("shutdown");
    assert_eq!(records(facts), vec!["/large.bin 200 canceled"; 100]);
}

/// The server closed them, so the records do not say that the clients left.
#[tokio::test]
async fn clients_that_take_no_bytes_are_recorded_as_canceled() {
    let events = Events::default();
    let _logging = events.capture();
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .write_timeout(WRITE_TIMEOUT)
        .start()
        .await
        .expect("server");
    let mut facts = server.control().subscribe_facts();
    let mut http1 = connect(&server).await;

    http1
        .write_all(b"GET /large.bin HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");

    let _http2 = http2_body(&server, "/large.bin").await;

    for _ in 0..2 {
        let fact = tokio::time::timeout(Duration::from_secs(10), facts.receive());
        let Ok(Ok(HostFact::RequestCompleted(request))) = fact.await else {
            panic!("a client that takes no bytes stayed connected");
        };
        assert_eq!(
            (request.outcome, request.client_closed),
            (RequestOutcome::Canceled, false)
        );
    }

    stop(server).await;
    assert_eq!(events.logged("connection.write_timeout").len(), 2);
}

#[tokio::test]
async fn a_file_that_gets_shorter_during_its_download_is_a_server_error() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let facts = server.control().subscribe_facts();
    let mut http1 = connect(&server).await;

    http1
        .write_all(b"GET /large.bin HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    read_until(&mut http1, "\r\n\r\n").await;

    let (_client, mut http2, _connection) = http2_body(&server, "/large.bin").await;

    std::fs::File::options()
        .write(true)
        .open(temp.path().join("public/large.bin"))
        .and_then(|file| file.set_len(1))
        .expect("a shorter file");
    let received = until_closed(&mut http1).await.len() as u64;
    assert!(received < LARGE, "{received} bytes");

    while let Some(Ok(data)) = http2.data().await {
        let _ = http2.flow_control().release_capacity(data.len());
    }

    stop(server).await;
    assert_eq!(records(facts), ["/large.bin 200 server_error"; 2]);
}

#[tokio::test]
async fn an_answer_php_gives_up_says_why() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let facts = server.control().subscribe_facts();

    for (path, status) in [
        ("/deadline-abort", "504"),
        ("/deadline-abort-after-head", "504"),
        ("/host-abort", "503"),
        ("/response-abort", "502"),
    ] {
        let response = exchange(&mut connect(&server).await, path).await;

        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{path}: {response}"
        );
    }

    stop(server).await;
    assert_eq!(
        records(facts),
        [
            "/deadline-abort 504 timeout",
            "/deadline-abort-after-head 504 timeout",
            "/host-abort 503 canceled",
            "/response-abort 502 sink_failure",
        ]
    );
}

/// A pool leaves its connections to another server, and drains the same way.
#[tokio::test]
async fn a_stopping_pool_takes_uploads_that_began_and_refuses_new_ones() {
    let temp = TempDir::new().expect("tempdir");
    let pool = php(&temp).start_pool().await.expect("pool");
    let request = |path: &str, body: Body| {
        let request = Request::post(path).body(body).expect("request");
        let response = pool.service().oneshot(request);

        async move {
            let response = response.await.expect("a response");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .expect("body");

            (status, String::from_utf8(body.to_vec()).expect("text"))
        }
    };
    let (mut rest, body) = tokio::io::duplex(64);
    let began = tokio::spawn(request(
        "/upload",
        Body::from_stream(tokio_util::io::ReaderStream::new(body)),
    ));

    rest.write_all(b"first").await.expect("half an upload");
    tokio::time::sleep(IDLE / 4).await;
    pool.control()
        .request_shutdown(drain())
        .await
        .expect("shutdown request");

    // This one's body never ends.
    let refused = tokio::time::timeout(
        LATE,
        request(
            "/late",
            Body::from_stream(tokio_stream::pending::<Result<Bytes, RuntimeError>>()),
        ),
    )
    .await
    .expect("refused before its body");

    assert_eq!(refused.0, StatusCode::SERVICE_UNAVAILABLE);
    drop(rest);
    assert_eq!(
        began.await.expect("task"),
        (StatusCode::OK, "generation-1:/upload".to_string())
    );
    pool.wait().await.expect("stopped");
}

#[tokio::test]
async fn a_graceful_stop_ends_at_its_deadline() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let facts = server.control().subscribe_facts();
    let mut upload = connect(&server).await;
    let mut page = connect(&server).await;
    let mut download = connect(&server).await;

    begin_upload(&mut upload).await;
    // Its script has sent its headers and half its body.
    page.write_all(b"GET /ordinary-barrier HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    download
        .write_all(b"GET /large.bin HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    read_until(&mut download, "\r\n\r\n").await;
    tokio::time::sleep(IDLE / 4).await;

    let started = Instant::now();
    let stopping = tokio::spawn(
        server.shutdown(
            ShutdownRequest::graceful()
                .drain(IDLE)
                .deadline(IDLE * 2)
                .build()
                .expect("shutdown request"),
        ),
    );

    for client in [&mut upload, &mut page] {
        let refused = read_response(client).await;

        assert!(refused.starts_with("HTTP/1.1 503"), "{refused}");
    }
    stopping.await.expect("task").expect("shutdown");

    let took = started.elapsed();

    assert!((IDLE * 2..IDLE * 2 + LATE).contains(&took), "{took:?}");
    assert_eq!(
        records(facts),
        [
            "/large.bin 200 canceled",
            "/ordinary-barrier 503 canceled",
            "/upload 503 canceled",
        ]
    );
}

#[tokio::test]
async fn a_second_stop_ends_everything_at_once() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp).start().await.expect("server");
    let facts = server.control().subscribe_facts();
    let control = server.control();
    let mut stream = connect(&server).await;
    let mut upload = connect(&server).await;
    let mut download = connect(&server).await;

    stream
        .write_all(b"GET /sse-barrier HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    read_until(&mut stream, "data: first").await;
    begin_upload(&mut upload).await;
    download
        .write_all(b"GET /large.bin HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("request");
    read_until(&mut download, "\r\n\r\n").await;

    let stopping = tokio::spawn(server.shutdown(drain()));

    tokio::time::sleep(IDLE).await;
    assert!(!stopping.is_finished());

    let started = Instant::now();

    control
        .request_shutdown(ShutdownRequest::forced(Some("second".to_string())))
        .await
        .expect("second stop");

    let stopped = stopping.await.expect("task").expect("shutdown").snapshot;

    assert_eq!(stopped.reason.as_deref(), Some("second"));
    assert!(started.elapsed() < LATE, "{:?}", started.elapsed());
    assert_eq!(
        records(facts),
        [
            "/large.bin 200 canceled",
            "/sse-barrier 200 canceled",
            "/upload 503 canceled",
        ]
    );
}

/// A transport handshake that waits for the client's first byte, and counts
/// how many wait at once.
#[derive(Clone, Default)]
struct FirstByte {
    waiting: Arc<AtomicUsize>,
    most: Arc<AtomicUsize>,
}

impl Acceptor for FirstByte {
    type Io = TcpStream;

    async fn accept(&self, stream: TcpStream) -> std::io::Result<Self::Io> {
        struct Waiting<'a>(&'a AtomicUsize);

        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }

        let waiting = self.waiting.fetch_add(1, Ordering::SeqCst) + 1;
        let _waiting = Waiting(&self.waiting);

        self.most.fetch_max(waiting, Ordering::SeqCst);
        stream.peek(&mut [0; 1]).await?;

        Ok(stream)
    }

    fn terminates_tls(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn a_handshake_takes_a_place() {
    let temp = TempDir::new().expect("tempdir");
    let handshakes = FirstByte::default();
    let server = server(&temp)
        .max_connections(places(2))
        .acceptor(handshakes.clone())
        .start()
        .await
        .expect("server");
    let mut silent = Vec::new();

    for _ in 0..4 {
        silent.push(connect(&server).await);
    }

    let mut client = connect(&server).await;

    assert!(
        exchange(&mut client, "/asset.txt")
            .await
            .ends_with("static")
    );
    assert_eq!(handshakes.most.load(Ordering::SeqCst), 2);

    stop(server).await;
}

#[tokio::test]
async fn a_handshake_takes_no_longer_than_the_idle_limit() {
    let temp = TempDir::new().expect("tempdir");
    let server = server(&temp)
        .connection_idle_timeout(IDLE)
        .acceptor(FirstByte::default())
        .start()
        .await
        .expect("server");
    let started = Instant::now();

    until_closed(&mut connect(&server).await).await;
    assert!((IDLE..IDLE + LATE).contains(&started.elapsed()));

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
