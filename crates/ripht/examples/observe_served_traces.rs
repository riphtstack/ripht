//! Serve an app with one traced worker out of three, sample requests by W3C
//! `traceparent` header, correlate `HostFact::RequestTraced` with its matching
//! `HostFact::RequestCompleted`, and swap trace patterns live without a
//! restart.
//!
//! The workers are this executable started again, so `main` builds the same
//! `App` in both and hands a worker process to `dispatch_with` before Tokio.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht --features serve --example observe_served_traces`

use std::error::Error;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use ripht::execution::TracePatterns;
use ripht::host::{FactReceiveError, FactSubscriber, HostFact, RequestCompletion, RequestTrace};
use ripht::{App, ShutdownRequest, TracePatterns as HostTracePatterns, TraceSample};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(30);
const UNSAMPLED_TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00";
const SAMPLED_TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

fn main() -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/php/trace");
    let patterns = TracePatterns::new()
        .include("Acme\\TraceDemo\\*")
        .include("PDO::*")
        .include("PDOStatement::*")
        .include("json_encode")
        .exclude("Acme\\TraceDemo\\Internal\\*")
        .capture_types(true);

    let app = App::discover(root)?.trace(patterns);
    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(app))
}

/// Samples a request when its W3C `traceparent` header has the sampled bit set (`-01`).
fn traceparent_sampled(request: &axum::http::request::Parts) -> bool {
    request
        .headers
        .get("traceparent")
        .and_then(|value| value.to_str().ok()?.split('-').nth(3))
        .and_then(|flags| u8::from_str_radix(flags, 16).ok())
        .is_some_and(|flags| flags & 1 == 1)
}

async fn serve(app: App) -> Result<(), Box<dyn Error>> {
    let server = timeout(
        DEADLINE,
        app.serve("127.0.0.1:0")
            .workers(3)
            .traced_workers(1)
            .trace_sample(TraceSample::from_request(traceparent_sampled))
            .start(),
    )
    .await
    .map_err(|_| "the server did not start within the deadline")??;
    let control = server.control();
    let address = server.local_address();
    let mut facts = control.subscribe_facts();
    println!("listening on http://{address} (3 workers, 1 traced)");

    let result = timeout(DEADLINE, async {
        // 1. Unsampled request runs on an untraced worker and produces no trace.
        let status = get(address, "/?sku=pump-400&qty=2", UNSAMPLED_TRACEPARENT).await?;
        let (unsampled_trace, unsampled_done) = next_request_facts(&mut facts).await?;
        println!(
            "\n#{} {} {} {} ({} µs) trace={}",
            unsampled_done.request_id,
            unsampled_done.method,
            unsampled_done.path,
            unsampled_done.status_code,
            unsampled_done.duration_ns / 1_000,
            unsampled_trace.is_some(),
        );
        assert_eq!(status, 200);
        assert!(
            unsampled_trace.is_none(),
            "unsampled request must not record a trace"
        );

        // 2. Sampled request records a nested call tree and observed types.
        let status = get(address, "/?sku=pump-400&qty=3", SAMPLED_TRACEPARENT).await?;
        let (sampled_trace, sampled_done) = next_request_facts(&mut facts).await?;
        let sampled_trace = sampled_trace.ok_or("expected RequestTrace for sampled request")?;
        assert_eq!(status, 200);
        assert_eq!(sampled_trace.request_id, sampled_done.request_id);
        print_trace(&sampled_trace, &sampled_done);

        let names = sampled_trace
            .trace
            .nodes
            .iter()
            .map(|node| sampled_trace.trace.names[node.name as usize].as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"Acme\\TraceDemo\\Checkout::submit"));
        assert!(names.contains(&"Acme\\TraceDemo\\Pricing::quote"));
        assert!(names.contains(&"PDO::prepare"));
        assert!(!names.iter().any(|name| name.contains("Internal\\Format")));
        assert!(!sampled_trace.trace.types.is_empty());

        // 3. Narrow the trace filter live with no restart.
        let narrowed = HostTracePatterns::new().include("Acme\\TraceDemo\\Checkout::*");
        let revision = control.set_trace_patterns(narrowed).await?;
        println!("\nupdated trace patterns live (revision {revision})");

        let status = get(address, "/?sku=valve-20&qty=4", SAMPLED_TRACEPARENT).await?;
        let (narrow_trace, narrow_done) = next_request_facts(&mut facts).await?;
        let narrow_trace = narrow_trace.ok_or("expected RequestTrace after live update")?;
        assert_eq!(status, 200);
        assert_eq!(narrow_trace.request_id, narrow_done.request_id);
        print_trace(&narrow_trace, &narrow_done);

        let narrow_names = narrow_trace
            .trace
            .nodes
            .iter()
            .map(|node| narrow_trace.trace.names[node.name as usize].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            narrow_names,
            [
                "Acme\\TraceDemo\\Checkout::__construct",
                "Acme\\TraceDemo\\Checkout::submit",
            ]
        );

        let demoted = control.snapshot()?.trace_demoted();
        println!("\ntrace_demoted: {demoted}");
        assert_eq!(demoted, 0);
        Ok::<_, Box<dyn Error>>(())
    })
    .await;

    let shutdown = ShutdownRequest::graceful()
        .reason("example complete")
        .drain(Duration::from_secs(2))
        .deadline(Duration::from_secs(5))
        .build()?;
    let outcome = match timeout(DEADLINE, server.shutdown(shutdown)).await {
        Ok(outcome) => outcome?,
        Err(_) => {
            control
                .shutdown(ShutdownRequest::forced(Some("example deadline".to_owned())))
                .await?;
            return Err("the server did not stop within the deadline".into());
        }
    };
    assert!(outcome.abandoned_request_ids.is_empty());

    result.map_err(|_| "requests did not finish within the deadline")??;
    println!("stopped cleanly with 0 abandoned requests");
    Ok(())
}

async fn next_request_facts(
    facts: &mut FactSubscriber,
) -> Result<(Option<RequestTrace>, RequestCompletion), Box<dyn Error>> {
    let mut trace = None;
    loop {
        match facts.receive().await {
            Ok(HostFact::RequestTraced(event)) => trace = Some(event),
            Ok(HostFact::RequestCompleted(done)) => return Ok((trace, done)),
            Ok(_) => {}
            Err(FactReceiveError::Lagged { dropped }) => {
                eprintln!("missed {dropped} host facts");
            }
            Err(error) => return Err(Box::new(error)),
        }
    }
}

fn print_trace(trace: &RequestTrace, done: &RequestCompletion) {
    println!(
        "\n#{} {} {} {} ({} µs, started_unix_ns={}):",
        done.request_id,
        done.method,
        done.path,
        done.status_code,
        done.duration_ns / 1_000,
        trace.trace.started_unix_ns,
    );
    for node in &trace.trace.nodes {
        let name = trace.trace.names[node.name as usize].as_str();
        println!(
            "  {}{} (+{} µs, {} µs)",
            "  ".repeat(node.depth as usize),
            name,
            node.started_ns / 1_000,
            node.elapsed_ns / 1_000,
        );
    }
    for entry in &trace.trace.types {
        let name = trace.trace.names[entry.name as usize].as_str();
        let args = entry
            .arguments
            .iter()
            .map(|set| {
                let mut parts = set
                    .kinds
                    .iter()
                    .map(|kind| format!("{kind:?}"))
                    .collect::<Vec<_>>();
                parts.extend(set.classes.iter().cloned());
                parts.join("|")
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut ret_parts = entry
            .returns
            .kinds
            .iter()
            .map(|kind| format!("{kind:?}"))
            .collect::<Vec<_>>();
        ret_parts.extend(entry.returns.classes.iter().cloned());
        let ret = ret_parts.join("|");
        println!("  type: {name}({args}) -> {ret}");
    }
}

async fn get(address: SocketAddr, target: &str, traceparent: &str) -> Result<u16, Box<dyn Error>> {
    let mut stream = TcpStream::connect(address).await?;
    let request = format!(
        "GET {target} HTTP/1.1\r\nHost: localhost\r\ntraceparent: {traceparent}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await?;
    let status = reply
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or("missing HTTP status line")?
        .parse::<u16>()?;
    Ok(status)
}
