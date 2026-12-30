//! Serve an app on four workers that recycle every 25 requests and send it a
//! barrage from eight concurrent clients. Every request holds a SQLite write
//! transaction, a persistent PDO transaction, an `flock`, a temp file, a socket
//! to a listener this example owns, a shutdown function and an object whose
//! constructor and destructor append to a ledger, then ends one of seven ways:
//! normally, `exit()`, an uncaught exception, a function redeclared at run
//! time, the memory limit, a client that closes a stream after its first event,
//! or a request that outlives the 500 ms request timeout, whose worker the
//! server kills.
//!
//! The example then reconciles the ledger by end, checks that PHP closed
//! every socket, probes the workers for held locks and transactions, and
//! compares descriptor counts. Exits non-zero when a check fails or startup,
//! the barrage, the probes or shutdown misses its deadline.
//!
//! The worker is this executable started again, so `main` builds the same
//! `App` in both and hands a worker process to `dispatch_with` before Tokio.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set, optionally
//! passing the number of requests (2000 by default):
//! `cargo run -p ripht --features serve --example worker_churn -- 20000`

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ripht::host::WorkerState;
use ripht::{App, HostControl, ShutdownRequest};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;

type Failure = Box<dyn Error + Send + Sync>;

const WORKERS: u32 = 4;
const CLIENTS: usize = 8;
const REQUESTS: usize = 2000;
const STEP_DEADLINE: Duration = Duration::from_secs(30);
const BARRAGE_DEADLINE: Duration = Duration::from_secs(90);

#[derive(Clone, Copy, PartialEq)]
enum End {
    Normal,
    Exit,
    Exception,
    Redeclare,
    Memory,
    Disconnect,
    Deadline,
}

impl End {
    const ALL: [Self; 7] = [
        Self::Normal,
        Self::Exit,
        Self::Exception,
        Self::Redeclare,
        Self::Memory,
        Self::Disconnect,
        Self::Deadline,
    ];

    /// Out of every 100 requests, 82 end normally and one outlives its deadline.
    fn of(id: usize) -> Self {
        match id % 100 {
            0 => Self::Deadline,
            1..=4 => Self::Disconnect,
            5..=8 => Self::Exit,
            9..=12 => Self::Exception,
            13..=15 => Self::Redeclare,
            16..=17 => Self::Memory,
            _ => Self::Normal,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Exit => "exit",
            Self::Exception => "exception",
            Self::Redeclare => "redeclare",
            Self::Memory => "memory",
            Self::Disconnect => "disconnect",
            Self::Deadline => "deadline",
        }
    }

    /// The status, a fragment of what the client reads, and the ledger
    /// entries PHP writes: constructor, destructor, shutdown function.
    fn expected(self) -> (u16, &'static str, [usize; 3]) {
        match self {
            Self::Normal | Self::Exit => (200, "held", [1, 1, 1]),
            Self::Exception => (500, "Uncaught RuntimeException", [1, 1, 1]),
            Self::Redeclare => (500, "Cannot redeclare", [1, 0, 1]),
            Self::Memory => (500, "Allowed memory size", [1, 0, 1]),
            Self::Disconnect => (200, "order 1\n\n", [1, 1, 1]),
            Self::Deadline => (504, "", [1, 0, 0]),
        }
    }
}

/// One request as its client saw it.
struct Outcome {
    id: usize,
    /// The start of a response that is not the expected one.
    unexpected: Option<String>,
    pid: Option<usize>,
    descriptors: Option<usize>,
    latency: Duration,
}

/// What the listener counted: connections accepted and connections PHP closed.
#[derive(Default)]
struct Sockets {
    accepted: AtomicUsize,
    closed: AtomicUsize,
}

fn main() -> Result<(), Failure> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/php/worker_churn");
    let app = App::discover(root)?;

    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }

    let requests = match std::env::args().nth(1) {
        Some(count) => count.parse()?,
        None => REQUESTS,
    };
    if requests < 100 {
        return Err("pass at least 100 requests, so every end runs".into());
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(app, requests))
}

async fn serve(app: App, requests: usize) -> Result<(), Failure> {
    let data = tempfile::tempdir()?;
    let server = timeout(
        STEP_DEADLINE,
        app.serve("127.0.0.1:0")
            .workers(WORKERS)
            .max_requests(25)
            .request_timeout(Duration::from_millis(500))
            .start(),
    )
    .await
    .map_err(|_| "startup missed its deadline")??;
    let control = server.control();
    println!(
        "listening on http://{}, {requests} requests from {CLIENTS} clients",
        server.local_address()
    );

    let checked = churn(server.local_address(), &control, data.path(), requests).await;
    let shutdown = ShutdownRequest::graceful()
        .reason("example complete")
        .drain(Duration::from_secs(2))
        .deadline(Duration::from_secs(5))
        .build()?;
    if timeout(STEP_DEADLINE, server.shutdown(shutdown))
        .await
        .is_err()
    {
        control
            .shutdown(ShutdownRequest::forced(Some("example deadline".to_owned())))
            .await?;
        return Err("shutdown missed its deadline".into());
    }

    checked
}

/// Runs the barrage and the probes and prints each check.
async fn churn(
    address: SocketAddr,
    control: &HostControl,
    dir: &Path,
    requests: usize,
) -> Result<(), Failure> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let sockets = Arc::new(Sockets::default());
    tokio::spawn(count_sockets(listener, Arc::clone(&sockets)));
    timeout(STEP_DEADLINE, idle(control))
        .await
        .map_err(|_| "startup missed its deadline: the pool never became idle")??;
    let host_before = host_descriptors()?;

    let started = Instant::now();
    let outcomes = timeout(BARRAGE_DEADLINE, barrage(address, dir, port, requests))
        .await
        .map_err(|_| "the barrage missed its deadline")??;
    let elapsed = started.elapsed();

    let probes = timeout(STEP_DEADLINE, async {
        while sockets.closed.load(Ordering::SeqCst) < sockets.accepted.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let probes = probe(address, dir).await?;
        idle(control).await?;
        Ok::<_, Failure>(probes)
    })
    .await
    .map_err(|_| "the probes missed their deadline, or the pool never became idle")??;
    // The server closes a connection shortly after its client has the response.
    let probed = Instant::now();
    while host_descriptors()? > host_before && probed.elapsed() < Duration::from_secs(1) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let host_after = host_descriptors()?;
    let ledger = ledger(&dir.join("ledger.log"), requests)?;

    let mut failed = 0;
    let mut check = |passed: bool, label: &str, detail: String| {
        println!(
            "{} {label:<24} {detail}",
            if passed { "ok  " } else { "FAIL" }
        );
        failed += usize::from(!passed);
    };

    println!(
        "\n     {:<24} {:>8} {:>9} {:>6} {:>6} {:>9}",
        "end", "requests", "response", "ctor", "dtor", "shutdown"
    );
    for end in End::ALL {
        let ended: Vec<&Outcome> = outcomes
            .iter()
            .filter(|outcome| End::of(outcome.id) == end)
            .collect();
        let responses = ended
            .iter()
            .filter(|outcome| outcome.unexpected.is_none())
            .count();
        let (_, _, entries) = end.expected();
        let totals: [usize; 3] =
            std::array::from_fn(|kind| ended.iter().map(|outcome| ledger[outcome.id][kind]).sum());
        let reconciled = ended.iter().all(|outcome| ledger[outcome.id] == entries);
        check(
            responses == ended.len() && reconciled,
            end.name(),
            format!(
                "{:>8} {responses:>9} {:>6} {:>6} {:>9}",
                ended.len(),
                totals[0],
                totals[1],
                totals[2]
            ),
        );
    }
    for outcome in &outcomes {
        if let Some(response) = &outcome.unexpected {
            println!(
                "     request {} got this after {:.1?}: {response:?}",
                outcome.id, outcome.latency
            );
        }
    }
    println!();

    let accepted = sockets.accepted.load(Ordering::SeqCst);
    let closed = sockets.closed.load(Ordering::SeqCst);
    check(
        accepted == requests && closed == accepted,
        "sockets closed by PHP",
        format!("{closed} of {accepted} accepted, {requests} requests"),
    );

    let probe_pids: BTreeSet<Option<u64>> =
        probes.iter().map(|probe| probe["pid"].as_u64()).collect();
    let probes_clean = probes.iter().all(|probe| {
        probe["write_lock"] == "free"
            && probe["flock"] == true
            && probe["persistent_in_transaction"] == false
    });
    check(
        probes_clean && probe_pids.len() > 1,
        "probes find nothing held",
        format!("{} shards on {} workers", probes.len(), probe_pids.len()),
    );

    let mut by_worker: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for outcome in &outcomes {
        if let (Some(pid), Some(descriptors)) = (outcome.pid, outcome.descriptors) {
            by_worker.entry(pid).or_default().push(descriptors);
        }
    }
    // A worker's first request also has its script open: PHP compiles it
    // then, and OPcache serves every later request without opening it.
    let base = by_worker
        .values()
        .flatten()
        .min()
        .copied()
        .unwrap_or_default();
    let flat = by_worker.values().all(|counts| {
        counts
            .iter()
            .all(|&count| count == base || count == base + 1)
            && counts.iter().filter(|&&count| count == base + 1).count() <= 1
    });
    check(
        flat,
        "worker descriptors",
        format!(
            "{base} at request start, {} on a worker's first, across {} processes",
            base + 1,
            by_worker.len()
        ),
    );
    check(
        by_worker.len() > WORKERS as usize,
        "workers recycled",
        format!(
            "{} processes served the barrage, then {WORKERS} idle",
            by_worker.len()
        ),
    );
    check(
        host_after == host_before,
        "host descriptors",
        format!("{host_before} before, {host_after} after"),
    );

    let mut latencies: Vec<Duration> = outcomes
        .iter()
        .filter(|outcome| End::of(outcome.id) == End::Normal)
        .map(|outcome| outcome.latency)
        .collect();
    latencies.sort();
    println!(
        "     {:<24} {:.0} req/s over {:.1?}; normal p50 {:.1?}, p99 {:.1?}",
        "throughput",
        requests as f64 / elapsed.as_secs_f64(),
        elapsed,
        latencies[latencies.len() / 2],
        latencies[latencies.len() * 99 / 100],
    );

    if failed > 0 {
        return Err(format!("{failed} checks failed").into());
    }
    Ok(())
}

/// Sends `requests` requests from `CLIENTS` concurrent clients. Each client
/// keeps to its own shard, so its requests take the shard's locks in turn.
async fn barrage(
    address: SocketAddr,
    dir: &Path,
    port: u16,
    requests: usize,
) -> Result<Vec<Outcome>, Failure> {
    let next = Arc::new(AtomicUsize::new(0));
    let mut clients = JoinSet::new();
    for shard in 0..CLIENTS {
        let next = Arc::clone(&next);
        let dir = dir.to_path_buf();
        clients.spawn(async move {
            let mut outcomes = Vec::new();
            loop {
                let id = next.fetch_add(1, Ordering::SeqCst);
                if id >= requests {
                    return Ok::<_, Failure>(outcomes);
                }
                outcomes.push(hold(address, &dir, port, id, shard).await?);
            }
        });
    }

    let mut outcomes = Vec::with_capacity(requests);
    while let Some(client) = clients.join_next().await {
        outcomes.extend(client??);
    }
    Ok(outcomes)
}

/// Sends one hold. A disconnect reads the stream's first event and closes.
async fn hold(
    address: SocketAddr,
    dir: &Path,
    port: u16,
    id: usize,
    shard: usize,
) -> Result<Outcome, Failure> {
    let end = End::of(id);
    let started = Instant::now();
    let target = format!(
        "/hold?id={id}&end={}&shard={shard}&port={port}&dir={}",
        end.name(),
        dir.display()
    );
    let (expected_status, fragment, _) = end.expected();
    let response = get(
        address,
        &target,
        (end == End::Disconnect).then_some(fragment),
    )
    .await?;
    let response = String::from_utf8_lossy(&response);
    let text = response.to_lowercase();
    let status = text.get(9..12).and_then(|status| status.parse().ok());
    let header = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|value| value.trim().parse::<usize>().ok())
    };

    Ok(Outcome {
        id,
        unexpected: (status != Some(expected_status) || !response.contains(fragment))
            .then(|| response.chars().take(600).collect()),
        pid: header("x-worker-pid:"),
        descriptors: header("x-worker-descriptors:"),
        latency: started.elapsed(),
    })
}

/// Probes every shard at once, so several workers respond.
async fn probe(address: SocketAddr, dir: &Path) -> Result<Vec<Value>, Failure> {
    let mut probes = JoinSet::new();
    for shard in 0..CLIENTS {
        let target = format!("/probe?shard={shard}&dir={}", dir.display());
        probes.spawn(async move { get(address, &target, None).await });
    }

    let mut found = Vec::new();
    while let Some(probe) = probes.join_next().await {
        let response = probe??;
        let body = find(&response, b"\r\n\r\n").ok_or("a probe sent no end of headers")?;
        found.push(serde_json::from_slice(&response[body + 4..])?);
    }
    Ok(found)
}

/// Sends one request and reads the response to its end, or only until
/// `until` appears and then closes.
async fn get(address: SocketAddr, target: &str, until: Option<&str>) -> Result<Vec<u8>, Failure> {
    let mut stream = TcpStream::connect(address).await?;
    let request = format!("GET {target} HTTP/1.0\r\nHost: localhost\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        if until.is_some_and(|until| find(&response, until.as_bytes()).is_some()) {
            return Ok(response);
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(response);
        }
        response.extend_from_slice(&chunk[..read]);
    }
}

/// Accepts PHP's connections and counts each one PHP closes.
async fn count_sockets(listener: TcpListener, sockets: Arc<Sockets>) {
    while let Ok((mut connection, _)) = listener.accept().await {
        sockets.accepted.fetch_add(1, Ordering::SeqCst);
        let sockets = Arc::clone(&sockets);
        tokio::spawn(async move {
            let mut byte = [0_u8; 1];
            if matches!(connection.read(&mut byte).await, Ok(0)) {
                sockets.closed.fetch_add(1, Ordering::SeqCst);
            }
        });
    }
}

/// Waits until all four workers are idle and nothing is queued.
async fn idle(control: &HostControl) -> Result<(), Failure> {
    loop {
        let snapshot = control.snapshot()?;
        let workers = snapshot.workers();
        if snapshot.queued() == 0
            && workers.len() == WORKERS as usize
            && workers
                .iter()
                .all(|worker| worker.state == WorkerState::Idle)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Counts each request's ledger entries: constructor, destructor, shutdown
/// function.
fn ledger(path: &Path, requests: usize) -> Result<Vec<[usize; 3]>, Failure> {
    let mut entries = vec![[0; 3]; requests];
    for line in std::fs::read_to_string(path)?.lines() {
        let (kind, id) = line.split_once(' ').ok_or("a ledger line has no id")?;
        let kind = ["ctor", "dtor", "shutdown"]
            .iter()
            .position(|known| *known == kind)
            .ok_or("a ledger line has an unknown event")?;
        let id: usize = id.parse()?;
        entries
            .get_mut(id)
            .ok_or("a ledger line names no request")?[kind] += 1;
    }
    Ok(entries)
}

fn host_descriptors() -> Result<usize, Failure> {
    Ok(std::fs::read_dir("/dev/fd")?.count())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
