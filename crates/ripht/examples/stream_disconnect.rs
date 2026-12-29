//! Serve an app on one worker whose `/stream` route sends server-sent events
//! while it holds a SQLite write transaction and an `flock`. A raw TCP client
//! reads the first event and closes; PHP stops the stream, and a probe on the
//! same worker takes both locks. Exits non-zero when a claim fails or
//! startup, a read or shutdown misses its deadline.
//!
//! The worker is this executable started again, so `main` builds the same
//! `App` in both and hands a worker process to `dispatch_with` before Tokio.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht --features serve --example stream_disconnect`

use std::error::Error;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use ripht::{App, ShutdownRequest};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(30);

fn main() -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/php/stream_disconnect");
    let app = App::discover(root)?;

    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(app))
}

/// What the client received, what the stream recorded in its shutdown
/// function, and what the probe found.
struct Observed {
    head: String,
    first_event: String,
    stream: Value,
    probe: Value,
}

async fn serve(app: App) -> Result<(), Box<dyn Error>> {
    let data = tempfile::tempdir()?;
    let server = timeout(DEADLINE, app.serve("127.0.0.1:0").workers(1).start())
        .await
        .map_err(|_| "the server did not start within the deadline")??;
    let control = server.control();
    let address = server.local_address();
    println!("listening on http://{address}");

    let observed = observe(address, data.path()).await;
    let shutdown = ShutdownRequest::graceful()
        .reason("example complete")
        .drain(Duration::from_secs(2))
        .deadline(Duration::from_secs(5))
        .build()?;
    if timeout(DEADLINE, server.shutdown(shutdown)).await.is_err() {
        control
            .shutdown(ShutdownRequest::forced(Some("example deadline".to_owned())))
            .await?;
        return Err("the server did not stop within the deadline".into());
    }

    let Observed {
        head,
        first_event,
        stream,
        probe,
    } = observed?;
    let steps = stream["steps"]
        .as_array()
        .ok_or("the stream recorded no steps")?;
    let same_worker = probe["pid"] == stream["pid"];
    let write_lock_free = probe["write_lock"] == "free";
    let flock_free = probe["flock"] == true;
    println!(
        "first event:              {}",
        first_event.trim_end().replace('\n', " | ")
    );
    println!(
        "steps the stream ran:     {} of {}",
        steps.len(),
        stream["events"]
    );
    println!("connection_aborted():     {}", stream["aborted"]);
    println!(
        "probe on the same worker: {} (pid {})",
        yes(same_worker),
        probe["pid"]
    );
    println!("SQLite write lock free:   {}", yes(write_lock_free));
    println!("flock free:               {}", yes(flock_free));

    assert!(head.starts_with("HTTP/1.0 200"), "{head}");
    assert!(head.contains("text/event-stream"), "{head}");
    assert!(!steps.is_empty(), "{stream}");
    assert!(
        stream["events"].as_u64() > Some(steps.len() as u64),
        "{stream}"
    );
    assert_eq!(stream["aborted"], 1, "{stream}");
    assert!(same_worker, "{stream} {probe}");
    assert!(write_lock_free, "{probe}");
    assert!(flock_free, "{probe}");

    Ok(())
}

/// Reads the first event and closes, waits for the stream's shutdown record,
/// then probes the worker.
async fn observe(address: SocketAddr, data: &Path) -> Result<Observed, Box<dyn Error>> {
    let mut client = TcpStream::connect(address).await?;
    let request = format!(
        "GET /stream?dir={} HTTP/1.0\r\nHost: localhost\r\n\r\n",
        data.display()
    );
    client.write_all(request.as_bytes()).await?;
    let received = timeout(DEADLINE, read_first_event(&mut client))
        .await
        .map_err(|_| "the first event did not arrive within the deadline")??;
    drop(client);

    let record = data.join("stream.json");
    timeout(DEADLINE, async {
        while !record.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "the stream did not stop within the deadline")?;

    // The worker takes the probe once the stream's request has ended, so the
    // record is complete by the time the probe responds.
    let probe = timeout(
        DEADLINE,
        get(address, &format!("/probe?dir={}", data.display())),
    )
    .await
    .map_err(|_| "the probe did not finish within the deadline")??;
    let stream = serde_json::from_slice(&std::fs::read(record)?)?;
    let (head, first_event) = received
        .split_once("\r\n\r\n")
        .ok_or("the stream sent no end of headers")?;

    Ok(Observed {
        head: head.to_owned(),
        first_event: first_event.to_owned(),
        stream,
        probe: serde_json::from_str(&probe)?,
    })
}

/// Reads the response head and the first event, which ends in a blank line.
async fn read_first_event(client: &mut TcpStream) -> Result<String, Box<dyn Error>> {
    let mut received = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        if let Some(body) = find(&received, b"\r\n\r\n").map(|head| head + 4)
            && let Some(event) = find(&received[body..], b"\n\n")
        {
            received.truncate(body + event + 2);
            return Ok(String::from_utf8(received)?);
        }
        let read = client.read(&mut chunk).await?;
        if read == 0 {
            return Err("the stream closed before its first event".into());
        }
        received.extend_from_slice(&chunk[..read]);
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Sends one request and returns its body.
async fn get(address: SocketAddr, target: &str) -> Result<String, Box<dyn Error>> {
    let mut stream = TcpStream::connect(address).await?;
    let request = format!("GET {target} HTTP/1.0\r\nHost: localhost\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    let (_, body) = response
        .split_once("\r\n\r\n")
        .ok_or("the probe sent no end of headers")?;

    Ok(body.to_owned())
}

fn yes(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}
