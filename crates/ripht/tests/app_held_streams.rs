//! Held server-sent event streams through `App::serve` and `App::pool` with
//! linked workers: PHP grants a hold with `Ripht-Stream`, the worker goes back
//! to the pool, and the host writes what Rust or PHP publishes on the channel.
//!
//! This binary is its own worker. The parent writes the application, names its
//! root in the environment the workers inherit, and serves it; a worker builds
//! the same app from that root and dispatches before anything else runs.

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::http::{Request, StatusCode};
use ripht::advanced::extension::HeldStreamsExtension;
use ripht::extension::ExtensionSet;
use ripht::{
    App, HeldStreams, RunningServer, ShutdownRequest, StreamError, StreamMessage, tower::Connection,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Names the application root for the workers.
const ROOT_ENV: &str = "RIPHT_TEST_HELD_STREAMS_ROOT";

/// While this file is in the root, a worker dispatches with
/// `ripht::worker::dispatch()`, which is given no app.
const PLAIN_DISPATCH: &str = "plain-dispatch";

/// How long one read or exchange may take.
const EXCHANGE: Duration = Duration::from_secs(10);

fn main() -> TestResult {
    if let Some(root) = std::env::var_os(ROOT_ENV) {
        let root = Path::new(&root);
        let dispatched = match root.join(PLAIN_DISPATCH).exists() {
            true => ripht::worker::dispatch()?,
            false => ripht::worker::dispatch_with(&App::discover(root)?)?,
        };

        if dispatched {
            return Ok(());
        }
    }

    let project = tempfile::tempdir()?;
    let root = project.path().to_owned();

    write_app(&root)?;

    // SAFETY: still single-threaded; the workers inherit the variable.
    unsafe { std::env::set_var(ROOT_ENV, &root) };
    // A worker marker left in the parent's environment must not turn holds on
    // for a server started without them.
    // SAFETY: still single-threaded.
    unsafe { std::env::set_var("RIPHT_WORKER_HELD_STREAMS", "1") };

    // A debug build needs up to 3 MB of stack here; Windows gives a main thread 1 MB.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn_scoped(scope, || {
                run_scenarios(&root).map_err(|error| error.to_string())
            })?
            .join()
            .expect("the scenarios don't panic")
            .map_err(Box::<dyn Error>::from)
    })?;

    a_cli_run_has_no_port(&root)
}

fn run_scenarios(root: &Path) -> TestResult {
    tokio::runtime::Runtime::new()?.block_on(async {
        tokio::time::timeout(Duration::from_secs(300), serve_scenarios(root)).await?
    })
}

async fn serve_scenarios(root: &Path) -> TestResult {
    let limits = HeldStreams::default().queue(NonZeroU32::new(4).ok_or("four")?)?;
    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(1)
        .request_timeout(Duration::from_secs(2))
        .held_streams(limits)
        .start()
        .await?;

    a_grant_frees_the_worker_and_both_sides_publish(&server).await?;
    an_event_published_while_php_runs_follows_its_body(&server).await?;
    a_stream_outlives_the_request_timeout(&server).await?;
    a_client_that_stops_reading_ends_only_its_stream(&server).await?;
    line_endings_split_and_bad_fields_write_nothing(&server).await?;
    responses_that_cannot_hold_are_stripped(&server).await?;
    an_http2_reset_releases_its_permit(&server).await?;
    server.shutdown(ShutdownRequest::forced(None)).await?;

    limits_refuse_visibly(root).await?;
    a_graceful_shutdown_ends_every_held_stream(root).await?;
    a_head_after_shutdown_holds_nothing(root).await?;
    a_pool_behind_axum_holds_and_its_shutdown_ends_the_hold(root).await?;
    without_the_setting_nothing_is_held(root).await?;
    a_worker_given_no_app_holds_and_publishes(root).await
}

/// (a) the worker is idle and serves again while the client stays connected,
/// and (b) events from `streams().publish` and from PHP in another request
/// arrive.
async fn a_grant_frees_the_worker_and_both_sides_publish(server: &RunningServer) -> TestResult {
    let address = server.local_address();
    let mut client = Client::open(address, "/?case=grant&channel=orders.4821").await?;
    let head = client.until("retry: 3000\n\n").await?;

    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        !head.to_ascii_lowercase().contains("ripht-stream"),
        "{head}"
    );

    let pid = header(&head, "x-pid")?;

    wait_for("the worker is idle while the client stays", || {
        server.control().snapshot().is_ok_and(|snapshot| {
            snapshot.held_streams() == 1
                && snapshot.workers()[0].state == ripht::host::WorkerState::Idle
        })
    })
    .await?;
    assert_eq!(get(address, "/?case=pid").await?["pid"].to_string(), pid);

    assert_eq!(
        server.streams().publish(
            "orders.4821",
            StreamMessage::new(r#"{"total":"19.99"}"#).event("paid")
        ),
        Ok(1)
    );
    client
        .until("event: paid\ndata: {\"total\":\"19.99\"}\n\n")
        .await?;

    let published = get(address, "/?case=publish&channel=orders.4821&data=from-php").await?;

    assert_eq!(published["count"], 1, "{published}");
    assert_eq!(published["pid"].to_string(), pid, "{published}");
    client.until("data: from-php\n\n").await?;

    server.streams().close("orders.4821");
    client.ended().await
}

/// (c) the host subscribes at the head, so an event published while the
/// granting script still runs arrives after PHP's body.
async fn an_event_published_while_php_runs_follows_its_body(server: &RunningServer) -> TestResult {
    let root = root();
    let mut client =
        Client::open(server.local_address(), "/?case=grant&channel=during&wait=1").await?;

    wait_for("the granting head left PHP", || {
        root.join("head-during").exists()
    })
    .await?;
    assert_eq!(
        server
            .streams()
            .publish("during", StreamMessage::new("published")),
        Ok(1)
    );
    fs::write(root.join("release-during"), "")?;

    let body = client.until("data: published\n\n").await?;
    let retry = body.find("retry: 3000").ok_or("PHP's first event")?;
    let done = body.find("data: php-done").ok_or("PHP's last event")?;

    assert!(
        retry < done && done < body.find("data: published").unwrap_or(0),
        "{body}"
    );

    server.streams().close("during");
    client.ended().await
}

/// (d) the stream lives past `request_timeout`, and the worker is not replaced.
async fn a_stream_outlives_the_request_timeout(server: &RunningServer) -> TestResult {
    let address = server.local_address();
    let mut client = Client::open(address, "/?case=grant&channel=late-event").await?;
    let pid = header(&client.until("retry: 3000\n\n").await?, "x-pid")?;

    tokio::time::sleep(Duration::from_secs(5)).await;

    assert_eq!(
        server
            .streams()
            .publish("late-event", StreamMessage::new("five seconds")),
        Ok(1)
    );
    client.until("data: five seconds\n\n").await?;
    assert_eq!(get(address, "/?case=pid").await?["pid"].to_string(), pid);

    server.streams().close("late-event");
    client.ended().await
}

/// (e) a client that stops reading is cut off; the other stream on the
/// channel keeps receiving.
async fn a_client_that_stops_reading_ends_only_its_stream(server: &RunningServer) -> TestResult {
    let address = server.local_address();
    let mut stalled = Client::open(address, "/?case=grant&channel=lag").await?;
    let mut reading = Client::open(address, "/?case=grant&channel=lag").await?;

    stalled.until("retry: 3000\n\n").await?;
    reading.until("retry: 3000\n\n").await?;
    wait_for("both streams are held", || held(server) == 2).await?;

    let padding = "x".repeat(60 * 1024);
    let mut published = 0;

    // The stalled stream leaves the channel once it falls behind; its
    // connection keeps the permit until the client reads or closes.
    while server
        .streams()
        .publish("lag", StreamMessage::new(format!("{published} {padding}")))?
        == 2
    {
        reading.until(&format!("data: {published} ")).await?;
        published += 1;

        if published == 2_000 {
            return Err("the stalled stream was never cut off".into());
        }
    }

    reading.until(&format!("data: {published} ")).await?;
    assert_eq!(
        server.streams().publish("lag", StreamMessage::new("still")),
        Ok(1)
    );
    reading.until("data: still\n\n").await?;
    stalled.ended().await?;
    wait_for("the stalled stream's permit is released", || {
        held(server) == 1
    })
    .await?;
    server.streams().close("lag");
    reading.ended().await
}

/// (l) CRLF, CR and LF each start a `data:` line, and CR or LF in `event` or
/// `id`, or NUL in `id`, is refused with nothing written, from Rust and PHP.
async fn line_endings_split_and_bad_fields_write_nothing(server: &RunningServer) -> TestResult {
    let address = server.local_address();
    let mut client = Client::open(address, "/?case=grant&channel=lines").await?;
    let streams = server.streams();

    client.until("retry: 3000\n\n").await?;

    for refused in [
        StreamMessage::new("x").event("a\nb"),
        StreamMessage::new("x").event("a\rb"),
        StreamMessage::new("x").id("a\r\nb"),
        StreamMessage::new("x").id("a\0b"),
    ] {
        assert!(matches!(
            streams.publish("lines", refused),
            Err(StreamError::InvalidMessage(_))
        ));
    }

    let refused = get(address, "/?case=publish&channel=lines&data=x&id=a%00b").await?;

    assert_eq!(refused["code"], 2, "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("handler_failed: ")),
        "{refused}"
    );

    streams.publish("lines", StreamMessage::new("a\r\nb\rc\nd").id("7"))?;

    let body = client.until("data: d\n\n\r\n").await?;
    let event = &body[body.find("retry: 3000\n\n").ok_or("retry")? + 13..];

    let expected = "id: 7\ndata: a\ndata: b\ndata: c\ndata: d\n\n";

    // The one chunk after PHP's: nothing the refused publishes wrote.
    assert_eq!(event, format!("\r\n{:x}\r\n{expected}\r\n", expected.len()));

    streams.close("lines");
    client.ended().await
}

/// (g) a grant on a 404 or `text/html`, and (m) two grants, `HEAD`, and a
/// 500: the header is stripped, the response ends, and nothing is held.
async fn responses_that_cannot_hold_are_stripped(server: &RunningServer) -> TestResult {
    let address = server.local_address();

    for path in [
        "/?case=other&status=404&channel=g1",
        "/?case=other&type=text/html&channel=g2",
        "/?case=other&double=1&channel=g3",
        "/?case=other&status=500&channel=g4",
    ] {
        let response = exchange(address, "GET", path).await?;

        assert!(response.contains("data: body"), "{path}: {response}");
        assert!(
            !response.to_ascii_lowercase().contains("ripht-stream"),
            "{path}: {response}"
        );
    }

    let head = exchange(address, "HEAD", "/?case=grant&channel=g5").await?;

    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        !head.to_ascii_lowercase().contains("ripht-stream"),
        "{head}"
    );

    for channel in ["g1", "g2", "g3", "second", "g4", "g5"] {
        assert_eq!(
            server.streams().publish(channel, StreamMessage::new("x")),
            Ok(0)
        );
    }

    assert_eq!(held(server), 0);

    Ok(())
}

/// (n) over HTTP/2, resetting one held stream releases its permit while
/// another stream on the same connection keeps receiving.
async fn an_http2_reset_releases_its_permit(server: &RunningServer) -> TestResult {
    let address = server.local_address();
    let (mut client, connection) =
        h2::client::handshake(TcpStream::connect(address).await?).await?;
    let task = tokio::spawn(connection);
    let origin = format!("http://localhost:{}", address.port());
    let mut bodies = Vec::new();
    let mut resets = Vec::new();

    for channel in ["h2-reset", "h2-kept"] {
        let request = Request::get(format!("{origin}/?case=grant&channel={channel}")).body(())?;
        let (response, stream) = client.send_request(request, true)?;
        let response = response.await?;

        assert_eq!(response.status(), StatusCode::OK);

        let mut body = response.into_body();
        let first = body.data().await.ok_or("a first event")??;

        assert_eq!(&first[..], b"retry: 3000\n\n");
        bodies.push(body);
        resets.push(stream);
    }

    wait_for("both HTTP/2 streams are held", || held(server) == 2).await?;
    resets[0].send_reset(h2::Reason::CANCEL);
    wait_for("the reset stream's permit is released", || {
        held(server) == 1
    })
    .await?;

    assert_eq!(
        server
            .streams()
            .publish("h2-kept", StreamMessage::new("kept")),
        Ok(1)
    );
    assert_eq!(
        &bodies[1].data().await.ok_or("the kept event")??[..],
        b"data: kept\n\n"
    );

    server.streams().close("h2-kept");
    drop(client);
    task.abort();
    wait_for("no stream is held", || held(server) == 0).await
}

/// (h, k) a grant past `max_streams` is answered 503 with `Retry-After` and
/// counted, and (j) a publish past `max_buffered_bytes` is `Full` and delivers
/// nothing, from Rust and from PHP.
async fn limits_refuse_visibly(root: &Path) -> TestResult {
    let limits = HeldStreams::default()
        .max_streams(NonZeroUsize::MIN)
        .max_buffered_bytes(NonZeroUsize::new(256).ok_or("256")?);
    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(1)
        .held_streams(limits)
        .start()
        .await?;
    let address = server.local_address();
    let mut client = Client::open(address, "/?case=grant&channel=bound").await?;

    client.until("retry: 3000\n\n").await?;
    wait_for("the stream is held", || held(&server) == 1).await?;

    let large = "x".repeat(300);

    assert_eq!(
        server
            .streams()
            .publish("bound", StreamMessage::new(large.clone())),
        Err(StreamError::Full)
    );

    let full = get(
        address,
        &format!("/?case=publish&channel=bound&data={large}"),
    )
    .await?;

    assert_eq!(full["code"], 2, "{full}");
    assert!(
        full["message"]
            .as_str()
            .is_some_and(|message| message.contains("max_buffered_bytes")),
        "{full}"
    );

    server
        .streams()
        .publish("bound", StreamMessage::new("small"))?;

    let body = client.until("data: small\n\n").await?;

    assert!(!body.contains("xxx"), "{body}");

    let refused = exchange(address, "GET", "/?case=grant&channel=second").await?;

    assert!(refused.starts_with("HTTP/1.1 503"), "{refused}");
    assert!(refused.contains("retry-after: 5\r\n"), "{refused}");
    assert!(!refused.contains("retry: 3000"), "{refused}");
    wait_for("the refusal is counted", || {
        server
            .control()
            .snapshot()
            .is_ok_and(|snapshot| snapshot.held_stream_refused() == 1)
    })
    .await?;

    server.streams().close("bound");
    client.ended().await?;
    server.shutdown(ShutdownRequest::forced(None)).await?;

    Ok(())
}

/// (f) a graceful shutdown with three held streams ends all three and
/// completes inside the drain.
async fn a_graceful_shutdown_ends_every_held_stream(root: &Path) -> TestResult {
    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(1)
        .held_streams(HeldStreams::default())
        .start()
        .await?;
    let address = server.local_address();
    let mut clients = Vec::new();

    for channel in ["one", "two", "three"] {
        let mut client = Client::open(address, &format!("/?case=grant&channel={channel}")).await?;

        client.until("retry: 3000\n\n").await?;
        clients.push(client);
    }

    wait_for("three streams are held", || held(&server) == 3).await?;

    let started = Instant::now();
    let shutdown = ShutdownRequest::graceful()
        .drain(Duration::from_secs(5))
        .deadline(Duration::from_secs(10))
        .build()?;

    server.shutdown(shutdown).await?;

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );

    for client in &mut clients {
        client.ended().await?;
    }

    Ok(())
}

/// (o) a head that arrives once the drain is under way, and (r) one that
/// arrives as soon as the shutdown request is acknowledged, hold nothing and
/// end after PHP's body.
async fn a_head_after_shutdown_holds_nothing(root: &Path) -> TestResult {
    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(2)
        .held_streams(HeldStreams::default())
        .start()
        .await?;
    let address = server.local_address();
    let streams = server.streams();
    let requests: Vec<_> = ["at-once", "during"]
        .into_iter()
        .map(|name| {
            tokio::spawn(async move {
                exchange(address, "GET", &format!("/?case=late&channel={name}"))
                    .await
                    .map_err(|error| error.to_string())
            })
        })
        .collect();

    wait_for("both scripts wait before their heads", || {
        root.join("waiting-at-once").exists() && root.join("waiting-during").exists()
    })
    .await?;
    server
        .control()
        .request_shutdown(
            ShutdownRequest::graceful()
                .drain(Duration::from_secs(10))
                .deadline(Duration::from_secs(20))
                .build()?,
        )
        .await?;
    fs::write(root.join("release-at-once"), "")?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    fs::write(root.join("release-during"), "")?;

    for request in requests {
        let response = tokio::time::timeout(EXCHANGE, request).await???;

        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("retry: 3000"), "{response}");
    }

    for channel in ["at-once", "during"] {
        assert_eq!(streams.publish(channel, StreamMessage::new("x")), Ok(0));
    }

    server.wait().await?;

    Ok(())
}

/// (i) the grant through `App::pool` behind `axum::serve` holds, and the
/// caller's `request_shutdown` in axum's shutdown future ends it, so axum's
/// wait for connections finishes.
async fn a_pool_behind_axum_holds_and_its_shutdown_ends_the_hold(root: &Path) -> TestResult {
    let pool = App::discover(root)?
        .pool()
        .workers(1)
        .held_streams(HeldStreams::default())
        .start()
        .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let control = pool.control();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let service = pool.service();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new()
                .fallback_service(service)
                .into_make_service_with_connect_info::<Connection>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stopped.await;
            let _ = control
                .request_shutdown(
                    ShutdownRequest::graceful()
                        .drain(Duration::from_secs(5))
                        .build()
                        .expect("a graceful request"),
                )
                .await;
        })
        .await
    });
    let mut client = Client::open(address, "/?case=grant&channel=pooled").await?;

    client.until("retry: 3000\n\n").await?;
    wait_for("the pooled stream is held", || {
        pool.control()
            .snapshot()
            .is_ok_and(|snapshot| snapshot.held_streams() == 1)
    })
    .await?;
    assert_eq!(
        pool.streams()
            .publish("pooled", StreamMessage::new("pooled")),
        Ok(1)
    );
    client.until("data: pooled\n\n").await?;

    let _ = stop.send(());

    tokio::time::timeout(EXCHANGE, server).await???;
    client.ended().await?;
    pool.wait().await?;

    Ok(())
}

/// (s) without `held_streams` the header is stripped, nothing is held, and
/// the native isn't registered.
async fn without_the_setting_nothing_is_held(root: &Path) -> TestResult {
    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(1)
        .start()
        .await?;
    let address = server.local_address();
    let response = exchange(address, "GET", "/?case=grant&channel=off").await?;

    assert!(response.contains("retry: 3000"), "{response}");
    assert!(
        !response.to_ascii_lowercase().contains("ripht-stream"),
        "{response}"
    );
    assert_eq!(
        server.streams().publish("off", StreamMessage::new("x")),
        Ok(0)
    );
    assert_eq!(get(address, "/?case=exists").await?["exists"], false);

    server.shutdown(ShutdownRequest::forced(None)).await?;

    Ok(())
}

/// A worker dispatched with `dispatch()` registers the native when holds are
/// on and announces the same fingerprint the server expects, and nothing
/// changes when they are off.
async fn a_worker_given_no_app_holds_and_publishes(root: &Path) -> TestResult {
    fs::write(root.join(PLAIN_DISPATCH), "")?;

    let held = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(1)
        .held_streams(HeldStreams::default())
        .start()
        .await;
    let plain = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(1)
        .start()
        .await;

    fs::remove_file(root.join(PLAIN_DISPATCH))?;

    let (held, plain) = (held?, plain?);
    let mut client = Client::open(held.local_address(), "/?case=grant&channel=plain").await?;

    client.until("retry: 3000\n\n").await?;

    let published = get(
        held.local_address(),
        "/?case=publish&channel=plain&data=plain",
    )
    .await?;

    assert_eq!(published["count"], 1, "{published}");
    client.until("data: plain\n\n").await?;
    held.shutdown(ShutdownRequest::forced(None)).await?;
    client.ended().await?;

    assert_eq!(
        get(plain.local_address(), "/?case=exists").await?["exists"],
        false
    );
    plain.shutdown(ShutdownRequest::forced(None)).await?;

    Ok(())
}

/// (p) PHP run in this process has no host port, so publishing throws
/// `no_port`.
fn a_cli_run_has_no_port(root: &Path) -> TestResult {
    let registered = ExtensionSet::default()
        .extension(HeldStreamsExtension)
        .build()?;
    let process = ripht::advanced::extension::EngineProcess::enter(registered)?;

    process.start(ripht::advanced::execution::SapiConfig::new())?;

    let response = App::discover(root)?
        .get("/?case=publish&channel=cli")
        .send()?;
    let body: Value = serde_json::from_slice(response.body())?;

    assert_eq!(body["code"], 13, "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("no_port: ")),
        "{body}"
    );

    Ok(())
}

/// One HTTP/1.1 connection whose response is read incrementally.
struct Client {
    stream: TcpStream,
    received: Vec<u8>,
    searched: usize,
}

impl Client {
    async fn open(address: SocketAddr, path: &str) -> TestResult<Self> {
        let mut stream = TcpStream::connect(address).await?;

        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await?;

        Ok(Self {
            stream,
            received: Vec::new(),
            searched: 0,
        })
    }

    /// Reads until `needle` follows what earlier calls found, and returns
    /// everything received so far.
    async fn until(&mut self, needle: &str) -> TestResult<String> {
        let needle = needle.as_bytes();

        tokio::time::timeout(EXCHANGE, async {
            loop {
                if let Some(at) = self.received[self.searched..]
                    .windows(needle.len())
                    .position(|window| window == needle)
                {
                    self.searched += at + needle.len();

                    return Ok(String::from_utf8_lossy(&self.received).into_owned());
                }

                let mut chunk = [0_u8; 64 * 1024];
                let read = self.stream.read(&mut chunk).await?;

                if read == 0 {
                    return Err(format!(
                        "the stream ended before {:?}",
                        String::from_utf8_lossy(needle)
                    )
                    .into());
                }

                self.received.extend_from_slice(&chunk[..read]);
            }
        })
        .await
        .map_err(|_| {
            format!(
                "no {:?} in time; received {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&self.received)
            )
        })?
    }

    /// Reads to the end of the response: its last chunk, or the close.
    async fn ended(&mut self) -> TestResult {
        tokio::time::timeout(EXCHANGE, async {
            let mut chunk = [0_u8; 64 * 1024];

            while !self.received.ends_with(b"0\r\n\r\n") {
                let read = self.stream.read(&mut chunk).await?;

                if read == 0 {
                    break;
                }

                self.received.extend_from_slice(&chunk[..read]);
            }

            Ok::<_, std::io::Error>(())
        })
        .await
        .map_err(|_| {
            format!(
                "the stream did not end; received {:?}",
                String::from_utf8_lossy(&self.received)
            )
        })??;

        Ok(())
    }
}

fn held(server: &RunningServer) -> usize {
    server
        .control()
        .snapshot()
        .map_or(usize::MAX, |snapshot| snapshot.held_streams())
}

fn root() -> PathBuf {
    PathBuf::from(std::env::var_os(ROOT_ENV).expect("the application root"))
}

fn header(head: &str, name: &str) -> TestResult<String> {
    head.lines()
        .find_map(|line| line.strip_prefix(&format!("{name}: ")))
        .map(str::to_owned)
        .ok_or_else(|| format!("no {name} in {head}").into())
}

async fn wait_for(what: &str, done: impl Fn() -> bool) -> TestResult {
    let deadline = Instant::now() + EXCHANGE;

    while !done() {
        if Instant::now() > deadline {
            return Err(format!("timed out: {what}").into());
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    Ok(())
}

async fn get(address: SocketAddr, path: &str) -> TestResult<Value> {
    let response = exchange(address, "GET", path).await?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("no response body: {response}"))?;

    if !head.starts_with("HTTP/1.1 200") {
        return Err(format!("{path}: {head}").into());
    }

    Ok(serde_json::from_str(body)?)
}

async fn exchange(address: SocketAddr, method: &str, path: &str) -> TestResult<String> {
    tokio::time::timeout(EXCHANGE, async {
        let mut stream = TcpStream::connect(address).await?;
        let request =
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");

        stream.write_all(request.as_bytes()).await?;

        let mut response = Vec::new();

        stream.read_to_end(&mut response).await?;

        Ok(String::from_utf8_lossy(&response).into_owned())
    })
    .await?
}

fn write_app(root: &Path) -> std::io::Result<()> {
    let public = root.join("public");

    fs::create_dir_all(&public)?;
    fs::write(root.join("composer.json"), "{}")?;
    fs::write(public.join("index.php"), SCRIPT)
}

const SCRIPT: &str = r#"<?php

declare(strict_types=1);

use function Ripht\Stream\Native\publish;

$root = dirname(__DIR__);
$case = $_GET['case'] ?? '';
$channel = $_GET['channel'] ?? 'orders';

function waitFor(string $file): void
{
    $until = hrtime(true) + 15_000_000_000;

    while (!is_file($file) && hrtime(true) < $until) {
        clearstatcache(true, $file);
        usleep(5_000);
    }
}

function grant(string $channel): void
{
    while (ob_get_level() > 0) {
        ob_end_flush();
    }

    header('Content-Type: text/event-stream');
    header('Ripht-Stream: ' . $channel);
    header('X-Pid: ' . getmypid());
    echo "retry: 3000\n\n";
}

if ($case === 'grant') {
    grant($channel);

    if (isset($_GET['wait'])) {
        flush();
        file_put_contents("{$root}/head-{$channel}", '');
        waitFor("{$root}/release-{$channel}");
        echo "data: php-done\n\n";
    }

    return;
}

if ($case === 'late') {
    file_put_contents("{$root}/waiting-{$channel}", '');
    waitFor("{$root}/release-{$channel}");
    grant($channel);

    return;
}

if ($case === 'other') {
    http_response_code((int) ($_GET['status'] ?? 200));
    header('Content-Type: ' . ($_GET['type'] ?? 'text/event-stream'));
    header('Ripht-Stream: ' . $channel);

    if (isset($_GET['double'])) {
        header('Ripht-Stream: second', false);
    }

    echo "data: body\n\n";

    return;
}

header('Content-Type: application/json');

$result = match ($case) {
    'publish' => (function () use ($channel): array {
        try {
            return ['count' => publish($channel, $_GET['data'] ?? 'x', $_GET['event'] ?? null, $_GET['id'] ?? null)];
        } catch (\RuntimeException $failure) {
            return ['code' => $failure->getCode(), 'message' => $failure->getMessage()];
        }
    })(),
    'exists' => ['exists' => function_exists('Ripht\Stream\Native\publish')],
    default => [],
};

echo json_encode($result + ['pid' => getmypid()], JSON_THROW_ON_ERROR);
"#;
