//! Traced workers: one of three workers starts with the tracer, sampled
//! requests prefer it and unsampled ones the others, neither waits for its
//! kind, and a sampled request that lands on an untraced worker is counted.

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use ripht::execution::TracePatterns;
use ripht::host::{FactSubscriber, HostFact, WorkerState};
use ripht::{App, PhpBuild, ServeErrorKind, ShutdownRequest, TraceSample};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

mod support;

use support::serve_fixture::write_php_build;

const LIMIT: Duration = Duration::from_secs(10);

fn main() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    fs::create_dir(root.join("public"))?;
    fs::write(root.join("composer.json"), "{}")?;
    fs::write(
        root.join("public/index.php"),
        r#"<?php
        function work(): int { return getmypid(); }
        if (isset($_GET['hold'])) {
            $root = dirname(__DIR__);
            touch("$root/held-{$_GET['hold']}");
            $until = microtime(true) + 10;
            while (!is_file("$root/release") && microtime(true) < $until) {
                usleep(10000);
                clearstatcache();
            }
        }
        echo work();"#,
    )?;
    let app = App::discover(root)?.trace(TracePatterns::new().include("work"));
    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }

    refusals(root)?;
    tokio::runtime::Runtime::new()?
        .block_on(async { tokio::time::timeout(LIMIT * 3, verify(app, root)).await? })
}

/// A sampled request is one carrying `x-trace`.
fn header_sampled(request: &axum::http::request::Parts) -> bool {
    request.headers.contains_key("x-trace")
}

async fn verify(app: App, root: &Path) -> Result<(), Box<dyn Error>> {
    let server = app
        .clone()
        .serve("127.0.0.1:0")
        .workers(3)
        .traced_workers(1)
        .trace_sample(TraceSample::from_request(header_sampled))
        .start()
        .await?;
    let address = server.local_address();
    let mut facts = server.control().subscribe_facts();

    let (traced_pid, traced) = request(address, "/", true, &mut facts).await?;
    assert!(
        traced,
        "a sampled request on an idle pool records its trace"
    );
    for _ in 0..5 {
        assert_eq!(
            request(address, "/", true, &mut facts).await?,
            (traced_pid.clone(), true),
            "sampled requests run on the traced worker"
        );
        let (pid, traced) = request(address, "/", false, &mut facts).await?;
        assert_ne!(
            pid, traced_pid,
            "unsampled requests prefer an untraced worker"
        );
        assert!(!traced);
    }

    let held = hold(address, root, "traced", true).await?;
    let (pid, traced) = request(address, "/", true, &mut facts).await?;
    assert_ne!(
        pid, traced_pid,
        "a sampled request does not wait for the busy traced worker"
    );
    assert!(!traced);
    assert_eq!(server.control().snapshot()?.trace_demoted(), 1);
    release(root, vec![held], &mut facts).await?;

    let first = hold(address, root, "untraced-1", false).await?;
    let second = hold(address, root, "untraced-2", false).await?;
    let (pid, traced) = request(address, "/", false, &mut facts).await?;
    assert_eq!(
        pid, traced_pid,
        "an unsampled request takes the traced worker rather than wait"
    );
    assert!(
        !traced,
        "an unsampled request records no trace on a traced worker"
    );
    release(root, vec![first, second], &mut facts).await?;
    assert_eq!(server.control().snapshot()?.trace_demoted(), 1);
    server.shutdown(ShutdownRequest::forced(None)).await?;

    // Every request replaces its worker: each slot's replacement keeps its kind.
    let server = app
        .serve("127.0.0.1:0")
        .workers(3)
        .traced_workers(1)
        .max_requests(1)
        .trace_sample(TraceSample::from_request(header_sampled))
        .start()
        .await?;
    let address = server.local_address();
    let mut facts = server.control().subscribe_facts();
    let mut pids = std::collections::HashSet::new();
    for _ in 0..6 {
        wait_until_idle(&server).await?;
        let (pid, traced) = request(address, "/", true, &mut facts).await?;
        assert!(traced, "a replaced traced worker still traces");
        pids.insert(pid);
        wait_until_idle(&server).await?;
        let (pid, traced) = request(address, "/", false, &mut facts).await?;
        assert!(!traced);
        pids.insert(pid);
    }
    assert!(pids.len() >= 10, "workers were replaced: {pids:?}");
    assert_eq!(server.control().snapshot()?.trace_demoted(), 0);
    server.shutdown(ShutdownRequest::forced(None)).await?;
    Ok(())
}

/// Each setting refuses before anything binds.
fn refusals(root: &Path) -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Runtime::new()?;
    let refused = |server: ripht::AppServer| match runtime.block_on(server.start()) {
        Err(ripht::Error::Serve(error)) => Some(error.kind()),
        _ => None,
    };
    let untraced = App::discover(root)?;
    assert_eq!(
        refused(untraced.serve("127.0.0.1:0").traced_workers(1)),
        Some(ServeErrorKind::Pool),
        "traced_workers needs a trace selection"
    );
    let traced = || App::discover(root).map(|app| app.trace(TracePatterns::new().include("work")));
    for count in [0, 3] {
        assert_eq!(
            refused(
                traced()?
                    .serve("127.0.0.1:0")
                    .workers(2)
                    .traced_workers(count)
            ),
            Some(ServeErrorKind::Pool),
            "traced_workers({count}) of 2"
        );
    }

    let runtime_root = root.join("build");
    write_php_build(&runtime_root, &std::env::current_exe()?)?;
    let served_by_a_build = || -> Result<ripht::AppServer, Box<dyn Error>> {
        let server = traced()?.serve("127.0.0.1:0").workers(2);
        Ok(server.worker_source(PhpBuild::open(&runtime_root)?))
    };
    for server in [
        served_by_a_build()?.traced_workers(1),
        served_by_a_build()?.trace_sample(TraceSample::from_request(header_sampled)),
    ] {
        let error = runtime
            .block_on(server.start())
            .err()
            .expect("every worker of a PHP build starts traced");
        assert_eq!(
            error.to_string(),
            "traced_workers and trace_sample apply to linked workers; the workers of a PHP build all start traced when the app has a trace selection."
        );
    }
    Ok(())
}

/// Sends one request and reports the worker's pid and whether it published a
/// trace.
async fn request(
    address: SocketAddr,
    path: &str,
    sampled: bool,
    facts: &mut FactSubscriber,
) -> Result<(String, bool), Box<dyn Error>> {
    let response = exchange(address, path, sampled).await?;
    let pid = response
        .rsplit("\r\n\r\n")
        .next()
        .ok_or("the response has no body")?
        .to_owned();
    Ok((pid, next_request_traced(facts).await?))
}

/// Whether the next completed request published a trace.
async fn next_request_traced(facts: &mut FactSubscriber) -> Result<bool, Box<dyn Error>> {
    tokio::time::timeout(LIMIT, async {
        let mut traced = false;
        loop {
            match facts.receive().await? {
                HostFact::RequestTraced(_) => traced = true,
                HostFact::RequestCompleted(_) => return Ok(traced),
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| "no request completed")?
}

/// Starts a request that holds its worker until `release`, and returns once
/// PHP is running it.
async fn hold(
    address: SocketAddr,
    root: &Path,
    name: &str,
    sampled: bool,
) -> Result<tokio::task::JoinHandle<std::io::Result<String>>, Box<dyn Error>> {
    let path = format!("/?hold={name}");
    let task = tokio::spawn(async move { exchange(address, &path, sampled).await });
    let marker = root.join(format!("held-{name}"));
    tokio::time::timeout(LIMIT, async {
        while !marker.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| format!("{name} never started"))?;
    Ok(task)
}

/// Waits until every worker is idle, replacements included.
async fn wait_until_idle(server: &ripht::RunningServer) -> Result<(), Box<dyn Error>> {
    tokio::time::timeout(LIMIT, async {
        loop {
            let snapshot = server.control().snapshot()?;
            if snapshot
                .workers()
                .iter()
                .all(|worker| worker.state == WorkerState::Idle)
            {
                return Ok::<_, Box<dyn Error>>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "the workers never became idle")?
}

/// Lets held requests finish and takes their facts off the stream.
async fn release(
    root: &Path,
    held: Vec<tokio::task::JoinHandle<std::io::Result<String>>>,
    facts: &mut FactSubscriber,
) -> Result<(), Box<dyn Error>> {
    fs::write(root.join("release"), "")?;
    for task in held {
        task.await??;
        next_request_traced(facts).await?;
    }
    fs::remove_file(root.join("release"))?;
    Ok(())
}

async fn exchange(address: SocketAddr, path: &str, sampled: bool) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(address).await?;
    let trace = if sampled { "X-Trace: 1\r\n" } else { "" };
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n{trace}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    Ok(response)
}
