use std::fs::File;
use std::io::{Read, Write};
use std::num::{NonZeroU32, NonZeroUsize};
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ripht_host::{
    DynamicRequest, HostFact, HostRouterConfig, HostRuntime, PhpRequestPayload, PhpResponseEvent,
    PoolConfig, ProcessModel, RequestOutcome, ResolverConfig, RuntimeAdapter, RuntimeError,
    ServeResolver, ShutdownRequest, WorkerCommand, WorkerCount, WorkerStopReason, host_router,
    project_request, serve_router,
};
use ripht_php_protocol::{WorkerControlAction, WorkerInputFrame};
use ripht_php_sapi::Engine;
use ripht_php_worker::{
    PhpWorker, WorkerEngine, WorkerRuntimeIdentity, WorkerRuntimeIdentityError,
};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// No passing test reaches it.
const LIMIT: Duration = Duration::from_secs(30);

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

const SCRIPT: &str = r#"<?php

declare(strict_types=1);

function record(string $phase, array $fields = []): void
{
    $line = json_encode(['phase' => $phase, 'aborted' => connection_aborted(), 'pid' => getmypid()] + $fields, JSON_THROW_ON_ERROR);
    file_put_contents(DATA . '/record.jsonl', $line . "\n", FILE_APPEND);
}

function sqlite(string $file, bool $persistent = false): PDO
{
    return new PDO('sqlite:' . DATA . "/{$file}", options: [
        PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
        PDO::ATTR_TIMEOUT => 0,
        PDO::ATTR_PERSISTENT => $persistent,
    ]);
}

function openDescriptors(): int
{
    $directory = is_dir('/proc/self/fd') ? '/proc/self/fd' : '/dev/fd';

    return count(array_filter(scandir($directory), ctype_digit(...)));
}

final class DestructMarker
{
    public function __destruct()
    {
        file_put_contents(DATA . '/destructed', (string) connection_aborted());
    }
}

if (($_GET['mode'] ?? '') === 'probe') {
    $level = ob_get_level();
    try {
        $main = sqlite('main.sqlite');
        $main->exec('BEGIN IMMEDIATE');
        $main->exec('ROLLBACK');
        $immediate = 'ok';
    } catch (PDOException $error) {
        $immediate = $error->getMessage();
    }
    $lock = fopen(DATA . '/lock', 'c');
    $locked = flock($lock, LOCK_EX | LOCK_NB);
    flock($lock, LOCK_UN);
    fclose($lock);
    $inTransaction = sqlite('persistent.sqlite', persistent: true)->inTransaction();
    unset($main);
    echo json_encode([
        'pid' => getmypid(),
        'aborted' => connection_aborted(),
        'ob_level' => $level,
        'begin_immediate' => $immediate,
        'flock' => $locked,
        'persistent_in_transaction' => $inTransaction,
        'descriptors' => openDescriptors(),
    ], JSON_THROW_ON_ERROR);

    return;
}

ignore_user_abort(($_GET['keep'] ?? '') === '1');
register_shutdown_function(static fn () => file_put_contents(DATA . '/shutdown', (string) connection_aborted()));

if (in_array($_GET['mode'] ?? '', ['page', 'stream'], true)) {
    touch(DATA . '/running');
    for ($wait = 0; !file_exists(DATA . '/release') && $wait < 20_000; $wait++) {
        usleep(1_000);
    }
    $lines = 200;
    if ($_GET['mode'] === 'stream') {
        header('Content-Type: text/event-stream');
        $lines = 20_000;
    }
    for ($line = 0; $line < $lines; $line++) {
        echo 'data: ', str_repeat('x', 200), "\n\n";
        flush();
        usleep(1_000);
    }
    touch(DATA . '/ended');

    return;
}

$marker = new DestructMarker();

$main = sqlite('main.sqlite');
$main->exec('CREATE TABLE IF NOT EXISTS t (v)');
$main->exec('BEGIN IMMEDIATE');
$main->exec('INSERT INTO t VALUES (1)');

$persistent = sqlite('persistent.sqlite', persistent: true);
$persistent->exec('CREATE TABLE IF NOT EXISTS t (v)');
$persistent->beginTransaction();
$persistent->exec('INSERT INTO t VALUES (1)');

$lock = fopen(DATA . '/lock', 'c');
flock($lock, LOCK_EX);

$socket = stream_socket_client(LISTENER, $errno, $error, 5) ?: throw new RuntimeException($error);

while (ob_get_level() > 0) {
    ob_end_flush();
}

header('Content-Type: text/event-stream');
echo "data: 1\n\n";
flush();
ob_start();
ob_start();
record('holding', ['ob_level' => ob_get_level()]);

for ($step = 2; $step <= 5; $step++) {
    for ($wait = 0; !file_exists(DATA . '/release') && $wait < 20_000; $wait++) {
        usleep(1_000);
    }
    echo "data: {$step}\n\n";
    flush();
    record('iteration');
}

record('end');
"#;

pub(super) fn main() -> TestResult {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--worker") {
        let marker = args.next().ok_or("worker needs its marker path")?;
        return worker(PathBuf::from(marker));
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(prove_disconnect_stops_the_stream())?;
    eprintln!(
        "php_client_disconnect: streams stopped, pages ran to their end, and the worker served on"
    );
    Ok(())
}

fn worker(marker: PathBuf) -> TestResult {
    relay_host_input(marker)?;
    PhpWorker::new(|_init: TestInit| {
        Engine::start().expect("engine failed to start");
        Ok::<_, WorkerRuntimeIdentityError>(WorkerEngine::new(WorkerRuntimeIdentity::try_new(
            "fixture:client-disconnect",
            "fixture",
            Vec::new(),
        )?))
    })
    .serve()?;

    Ok(())
}

/// Puts a pipe on stdin and copies the host's frames into it, appending
/// `client_closed` to `marker` for each such control frame once the worker
/// has read it.
fn relay_host_input(marker: PathBuf) -> std::io::Result<()> {
    let mut host = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let (worker_input, mut relay) = std::io::pipe()?;
    let unread = worker_input.try_clone()?;
    // SAFETY: both descriptors are open; `dup2` replaces fd 0 before the
    // worker reads it, and `worker_input` stays owned by this function.
    if unsafe { libc::dup2(worker_input.as_raw_fd(), 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    drop(worker_input);

    std::thread::spawn(move || {
        if relay_message(&mut host, &mut relay, 1).is_err() {
            return;
        }
        while let Ok(frame) = relay_message(&mut host, &mut relay, 2) {
            if let Ok(WorkerInputFrame::<IgnoredAny>::Control {
                action: WorkerControlAction::ClientClosed,
                ..
            }) = serde_json::from_slice(&frame)
            {
                while unread_bytes(&unread) > 0 {
                    std::thread::yield_now();
                }
                let mut events = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&marker)
                    .expect("marker");
                events.write_all(b"client_closed\n").expect("marker write");
            }
        }
    });

    Ok(())
}

/// Copies one message, which starts with `lengths` lengths: one for the init
/// message, two for every frame after it.
fn relay_message(
    host: &mut File,
    relay: &mut std::io::PipeWriter,
    lengths: usize,
) -> std::io::Result<Vec<u8>> {
    let mut start = vec![[0_u8; 4]; lengths];
    host.read_exact(start.as_flattened_mut())?;
    let length = start
        .iter()
        .map(|length| u32::from_be_bytes(*length))
        .sum::<u32>();
    let mut message = vec![0_u8; length as usize];
    host.read_exact(&mut message)?;

    relay.write_all(start.as_flattened())?;
    relay.write_all(&message)?;

    Ok(message)
}

fn unread_bytes(pipe: &std::io::PipeReader) -> libc::c_int {
    let mut unread: libc::c_int = 0;
    // SAFETY: `pipe` is an open descriptor and FIONREAD writes one `c_int`.
    if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut unread) } < 0 {
        return 0;
    }
    unread
}

async fn prove_disconnect_stops_the_stream() -> TestResult {
    let root = tempfile::tempdir()?;
    let public = root.path().join("public");
    let data = root.path().join("data");
    std::fs::create_dir(&public)?;
    std::fs::create_dir(&data)?;
    let marker = root.path().join("marker");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let script = SCRIPT.replacen(
        "declare(strict_types=1);",
        &format!(
            "declare(strict_types=1);\n\nconst DATA = {:?};\nconst LISTENER = {:?};",
            data.display().to_string(),
            format!("tcp://{}", listener.local_addr()?),
        ),
        1,
    );
    std::fs::write(public.join("index.php"), script)?;

    let runtime = runtime(root.path(), &marker).await?;
    let unanswered = Arc::new(AtomicUsize::new(0));
    let (address, shutdown, server) = server(Arc::clone(&runtime), Arc::clone(&unanswered)).await?;
    let fresh = probe(address).await?;

    let mut descriptors = Vec::new();
    for number in 1..=50 {
        let probe = Cycle {
            number,
            ignore_user_abort: false,
        }
        .run(address, &listener, &data, &marker)
        .await?;
        assert_eq!(probe["pid"], fresh["pid"], "cycle {number}: {probe}");
        descriptors.push(probe["descriptors"].as_u64().ok_or("descriptor count")?);
    }
    // A descriptor the worker kept from an earlier request can close later,
    // so the count may fall; it must never grow.
    assert!(
        descriptors.iter().all(|count| *count <= descriptors[0]),
        "worker descriptors across 50 aborted requests: {descriptors:?}"
    );

    let kept = Cycle {
        number: 51,
        ignore_user_abort: true,
    }
    .run(address, &listener, &data, &marker)
    .await?;
    assert_eq!(kept["pid"], fresh["pid"], "{kept}");
    eprintln!(
        "php_client_disconnect: fresh {fresh}; descriptors {}..{}",
        descriptors[0],
        descriptors[descriptors.len() - 1]
    );

    let mut facts = runtime.control().subscribe_facts();
    let told = count(&marker, "client_closed");
    for (method, mode) in [("GET", "page"), ("HEAD", "page"), ("GET", "stream")] {
        let ended = leave_before_the_answer(address, &unanswered, &data, method, mode).await?;
        assert_eq!(ended, mode == "page", "{method} {mode} reached its end");
        let probe = probe(address).await?;
        assert_eq!(probe["pid"], fresh["pid"], "{method} {mode}: {probe}");
    }
    assert_eq!(count(&marker, "client_closed"), told + 1);

    let _ = shutdown.send(());
    server.await?;
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await?;

    let mut left = Vec::new();
    let mut exits = Vec::new();
    while let Ok(fact) = facts.try_receive() {
        match fact {
            HostFact::RequestCompleted(request) if request.status_code == 499 => {
                assert_eq!(request.outcome, RequestOutcome::ClientClosed);
                assert!(request.client_closed);
                left.push(request.method);
            }
            HostFact::WorkerExited { reason, .. } => exits.push(reason),
            _ => {}
        }
    }
    assert_eq!(left, ["GET", "HEAD", "GET"]);
    assert_eq!(exits, [Some(WorkerStopReason::Shutdown)]);

    Ok(())
}

/// Leaves while the script runs and has sent nothing. Returns whether the
/// script then reached its end.
async fn leave_before_the_answer(
    address: std::net::SocketAddr,
    unanswered: &AtomicUsize,
    data: &Path,
    method: &str,
    mode: &str,
) -> TestResult<bool> {
    for name in ["running", "release", "ended", "shutdown"] {
        let _ = std::fs::remove_file(data.join(name));
    }
    let mut client = tokio::net::TcpStream::connect(address).await?;
    client
        .write_all(
            format!("{method} /index.php?mode={mode} HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    wait_for(|| data.join("running").exists(), "the script to run").await?;
    drop(client);
    wait_for(
        || unanswered.load(Ordering::Relaxed) == 0,
        "the host to see the close",
    )
    .await?;
    std::fs::write(data.join("release"), "")?;
    wait_for(
        || data.join("shutdown").exists(),
        "the script's shutdown function",
    )
    .await?;

    Ok(data.join("ended").exists())
}

/// One stream whose client disconnects while the script holds its resources,
/// then a probe of the same worker.
struct Cycle {
    number: usize,
    ignore_user_abort: bool,
}

impl Cycle {
    async fn run(
        &self,
        address: std::net::SocketAddr,
        listener: &tokio::net::TcpListener,
        data: &Path,
        marker: &Path,
    ) -> TestResult<Value> {
        for name in ["record.jsonl", "release", "shutdown", "destructed"] {
            let _ = std::fs::remove_file(data.join(name));
        }

        let mut client = tokio::net::TcpStream::connect(address).await?;
        client
            .write_all(
                format!(
                    "GET /index.php?keep={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
                    u8::from(self.ignore_user_abort)
                )
                .as_bytes(),
            )
            .await?;
        let (mut held, _) = tokio::time::timeout(LIMIT, listener.accept())
            .await
            .map_err(|_| "timed out waiting for the script's socket")??;
        read_until(&mut client, b"data: 1\n\n").await?;
        // A close during the script's first `flush()` ends it there.
        wait_for(
            || data.join("record.jsonl").exists(),
            "the script to hold its resources",
        )
        .await?;
        drop(client);

        wait_for(
            || count(marker, "client_closed") >= self.number,
            "the close to reach the worker",
        )
        .await?;
        std::fs::write(data.join("release"), "")?;
        wait_for(
            || data.join("shutdown").exists(),
            "the script's shutdown function",
        )
        .await?;
        let probe = probe(address).await?;

        let mut byte = [0_u8; 1];
        let read = tokio::time::timeout(LIMIT, held.read(&mut byte))
            .await
            .map_err(|_| "the script's socket stayed open")??;
        assert_eq!(read, 0, "the script's socket stayed open");

        let records: Vec<Value> = std::fs::read_to_string(data.join("record.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        let phases: Vec<&str> = records
            .iter()
            .filter_map(|record| record["phase"].as_str())
            .collect();
        if self.ignore_user_abort {
            assert_eq!(
                phases,
                [
                    "holding",
                    "iteration",
                    "iteration",
                    "iteration",
                    "iteration",
                    "end"
                ],
                "{records:?}"
            );
            assert_eq!(records[5]["aborted"], 1);
        } else {
            assert_eq!(phases, ["holding"], "{records:?}");
        }
        assert_eq!(records[0]["ob_level"], 2);
        assert_eq!(std::fs::read_to_string(data.join("shutdown"))?, "1");
        assert_eq!(std::fs::read_to_string(data.join("destructed"))?, "1");

        assert_eq!(probe["aborted"], 0, "{probe}");
        assert_eq!(probe["ob_level"], 0, "{probe}");
        assert_eq!(probe["begin_immediate"], "ok", "{probe}");
        assert_eq!(probe["flock"], true, "{probe}");
        assert_eq!(probe["persistent_in_transaction"], false, "{probe}");

        Ok(probe)
    }
}

async fn probe(address: std::net::SocketAddr) -> TestResult<Value> {
    Ok(serde_json::from_slice(
        &get(address, "/index.php?mode=probe").await?,
    )?)
}

async fn runtime(
    root: &Path,
    marker: &Path,
) -> TestResult<Arc<HostRuntime<TestInit, PhpRequestPayload>>> {
    let command = WorkerCommand::new(std::env::current_exe()?)?
        .arg("--worker")
        .arg(marker);
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::MIN)
        .max_requests(NonZeroU32::new(1_000).expect("request budget"))
        .request_timeout(LIMIT * 2)
        .startup_timeout(LIMIT)
        .shutdown_grace(Duration::from_millis(50))
        .process_model(ProcessModel::Exec)
        .build()?;
    let resolver = ServeResolver::new(root, &ResolverConfig::default())?;

    Ok(Arc::new(
        HostRuntime::start(config, vec![command], TestInit, resolver).await?,
    ))
}

/// One request the host has neither responded to nor dropped.
struct PendingRequest(Arc<AtomicUsize>);

impl Drop for PendingRequest {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn server(
    runtime: Arc<HostRuntime<TestInit, PhpRequestPayload>>,
    unanswered: Arc<AtomicUsize>,
) -> TestResult<(
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
)> {
    let router = host_router(
        runtime,
        || PhpAdapter,
        HostRouterConfig::new(NonZeroUsize::new(1024).expect("body limit")),
    )
    .layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            unanswered.fetch_add(1, Ordering::Relaxed);
            let request_held = PendingRequest(Arc::clone(&unanswered));

            async move {
                let response = next.run(request).await;
                drop(request_held);

                response
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown, signal) = oneshot::channel();
    let server = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    Ok((address, shutdown, server))
}

async fn read_until(stream: &mut tokio::net::TcpStream, needle: &[u8]) -> TestResult {
    let mut received = Vec::new();
    let mut chunk = [0_u8; 1024];
    tokio::time::timeout(LIMIT, async {
        while !received
            .windows(needle.len())
            .any(|window| window == needle)
        {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Err("stream ended before the first event".into());
            }
            received.extend_from_slice(&chunk[..read]);
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await
    .map_err(|_| "timed out waiting for the first event")?
}

async fn get(address: std::net::SocketAddr, path: &str) -> TestResult<Vec<u8>> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let body = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| response[index + 4..].to_vec())
        .ok_or("HTTP response has no body separator")?;

    Ok(body)
}

fn count(path: &Path, line: &str) -> usize {
    std::fs::read_to_string(path).map_or(0, |contents| {
        contents
            .lines()
            .filter(|candidate| *candidate == line)
            .count()
    })
}

async fn wait_for(ready: impl Fn() -> bool, what: &str) -> TestResult {
    tokio::time::timeout(LIMIT, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for {what}").into())
}
