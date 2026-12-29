//! Host calls through `App::serve` and `App::pool` with linked workers: PHP
//! calls `Ripht\Host\Native\call`, the handler runs in this process, and PHP
//! receives its bytes or a `RuntimeException` naming why there are none.
//!
//! This binary is its own worker. The parent writes the application, names its
//! root in the environment the workers inherit, and serves it; a worker builds
//! the same app from that root and dispatches before anything else runs.

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ripht::advanced::extension::{Bytes, HostCall, HostControlExtension};
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName, ExtensionRegistry,
    ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use ripht::{App, ProcessModel, ShutdownRequest, tower::Connection};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Names the application root for the workers.
const ROOT_ENV: &str = "RIPHT_TEST_HOST_CALLS_ROOT";

/// While this file is in the root, a worker builds its app without the host
/// call extension.
const BARE_MARKER: &str = "bare-worker";

/// The serving process's pid, so a worker can tell itself from the parent.
const PARENT_PID_ENV: &str = "RIPHT_TEST_HOST_CALLS_PARENT";

/// How long one HTTP exchange may take.
const EXCHANGE: Duration = Duration::from_secs(20);

/// Every call `count` answered.
static COUNTED: AtomicUsize = AtomicUsize::new(0);

/// Every `sleep` handler the host started.
static SLEEPS_STARTED: AtomicUsize = AtomicUsize::new(0);

/// Every `sleep` handler whose future was dropped, finished or not.
static SLEEPS_DROPPED: AtomicUsize = AtomicUsize::new(0);

struct SleepDropped;

impl Drop for SleepDropped {
    fn drop(&mut self) {
        SLEEPS_DROPPED.fetch_add(1, Ordering::SeqCst);
    }
}

/// The handlers the PHP application calls.
struct Calls;

impl Extension for Calls {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("host-calls").expect("a valid name"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::HostCall)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let mut calls = registry.host_calls()?;

        calls.register("echo", |call: HostCall| async move {
            Ok(call.payload().clone())
        })?;
        calls.register("fails", |_| async {
            Err("no thumbnail for you".to_string())
        })?;
        calls.register("panics", |_| async { panic!("the handler broke") })?;
        calls.register("panics-first", |call: HostCall| {
            assert!(!call.payload().is_empty(), "the handler broke first");

            async { Ok(Bytes::new()) }
        })?;
        calls.register("count", |_| async {
            let counted = COUNTED.fetch_add(1, Ordering::SeqCst) + 1;

            Ok(Bytes::from(counted.to_string()))
        })?;
        calls.register("sleep", |call: HostCall| {
            SLEEPS_STARTED.fetch_add(1, Ordering::SeqCst);
            let dropped = SleepDropped;
            let seconds = String::from_utf8_lossy(call.payload()).parse::<u64>();

            async move {
                let _dropped = dropped;
                let seconds = seconds.map_err(|error| error.to_string())?;

                tokio::time::sleep(Duration::from_secs(seconds)).await;

                Ok(Bytes::from_static(b"slept"))
            }
        })?;
        calls.register("kill", |call: HostCall| async move {
            let pid = String::from_utf8_lossy(call.payload())
                .parse::<u32>()
                .map_err(|error| error.to_string())?;

            kill(pid);

            tokio::time::sleep(Duration::from_secs(30)).await;

            Ok(Bytes::new())
        })
    }
}

fn extensions(root: &Path) -> Result<RegisteredExtensions, ExtensionError> {
    let set = ExtensionSet::new().add(HostControlExtension);

    let worker =
        std::env::var(PARENT_PID_ENV).is_ok_and(|parent| parent != std::process::id().to_string());

    match worker && root.join(BARE_MARKER).exists() {
        true => set.build(),
        false => set.add(Calls).build(),
    }
}

fn app(root: &Path) -> TestResult<App> {
    let owned = root.to_owned();

    Ok(App::discover(root)?.extensions(move || extensions(&owned)))
}

fn main() -> TestResult {
    if let Some(root) = std::env::var_os(ROOT_ENV)
        && ripht::worker::dispatch_with(&app(Path::new(&root))?)?
    {
        return Ok(());
    }

    let project = tempfile::tempdir()?;
    let root = project.path().to_owned();

    write_app(&root)?;

    // SAFETY: still single-threaded; the workers inherit both variables.
    unsafe {
        std::env::set_var(ROOT_ENV, &root);
        std::env::set_var(PARENT_PID_ENV, std::process::id().to_string());
    }

    tokio::runtime::Runtime::new()?.block_on(async {
        tokio::time::timeout(Duration::from_secs(240), serve_scenarios(&root)).await?
    })?;

    in_process_has_no_port(&root)
}

async fn serve_scenarios(root: &Path) -> TestResult {
    for model in [
        #[cfg(unix)]
        ProcessModel::Fork,
        ProcessModel::Exec,
    ] {
        let server = app(root)?
            .serve("127.0.0.1:0")
            .workers(1)
            .process_model(model)
            .start()
            .await?;
        let address = server.local_address();

        calls_return_bytes_and_name_their_failures(address).await?;
        the_wait_aborts_the_handler(address).await?;
        a_client_close_aborts_the_handler_and_keeps_the_worker(address).await?;
        a_finished_page_calls_the_host_after_its_client_left(root, address).await?;
        server.shutdown(ShutdownRequest::forced(None)).await?;
    }

    pooled_calls_behind_a_caller_owned_server(root).await?;
    four_workers_count_once_and_share_host_control(root).await?;
    a_replaced_worker_calls_again(root).await?;
    a_worker_without_the_extension_is_refused(root).await
}

/// (a) bytes and 1 MiB intact, (b) errors and panics then the same pid, (c) an
/// unknown name, (h) the native's names, and every reason PHP can reach here.
async fn calls_return_bytes_and_name_their_failures(address: SocketAddr) -> TestResult {
    let bytes = get(address, "/?case=bytes").await?;
    let all: Vec<u8> = (0..=u8::MAX).collect();

    assert_eq!(bytes["reply"], hex(&all), "{bytes}");
    assert_eq!(
        get(address, "/?case=mebibyte").await?["same"],
        true,
        "a 1 MiB payload of 0xff comes back intact"
    );

    let pid = bytes["pid"].clone();

    for (case, code, prefix) in [
        ("fails", 2, "handler_failed: no thumbnail for you"),
        ("panics", 3, "handler_panicked: the handler broke"),
        (
            "panics-first",
            3,
            "handler_panicked: the handler broke first",
        ),
        ("unknown", 1, "unknown_call: "),
        ("invalid-name", 5, "invalid_name: "),
        ("over", 4, "payload_too_large: "),
    ] {
        let failed = get(address, &format!("/?case={case}")).await?;

        assert_eq!(failed["code"], code, "{case}: {failed}");
        assert!(
            failed["message"]
                .as_str()
                .is_some_and(|message| message.starts_with(prefix)),
            "{case}: {failed}"
        );
        assert_eq!(failed["pid"], pid, "{case} ran on the same worker");
    }

    let names = get(address, "/?case=names").await?;

    assert_eq!(names["exists"], true, "{names}");
    assert_eq!(names["reply"], "case-blind", "{names}");
    assert_eq!(
        names["extra"], r"Ripht\Host\Native\call() expects at most 3 arguments, 4 given",
        "{names}"
    );

    Ok(())
}

/// (d) the call's own wait aborts the handler, and (e) `max_execution_time`
/// clamps the wait so the script ends before the limit.
async fn the_wait_aborts_the_handler(address: SocketAddr) -> TestResult {
    let dropped = SLEEPS_DROPPED.load(Ordering::SeqCst);
    let waited = get(address, "/?case=timeout").await?;

    assert_eq!(waited["code"], 7, "{waited}");
    assert!(
        waited["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("timeout: ")),
        "{waited}"
    );

    let elapsed = waited["elapsed_ms"].as_f64().unwrap_or_default();

    assert!((450.0..2_500.0).contains(&elapsed), "{waited}");
    wait_for("the timed-out handler is dropped", || {
        SLEEPS_DROPPED.load(Ordering::SeqCst) > dropped
    })
    .await?;

    let limited = get(address, "/?case=time-limit").await?;

    assert_eq!(limited["code"], 7, "{limited}");
    assert_eq!(limited["finished"], true, "{limited}");

    Ok(())
}

/// (f) a streaming request whose client leaves mid-call: PHP sees
/// `client_closed`, the handler is dropped, and the worker serves on.
async fn a_client_close_aborts_the_handler_and_keeps_the_worker(address: SocketAddr) -> TestResult {
    let started = SLEEPS_STARTED.load(Ordering::SeqCst);
    let dropped = SLEEPS_DROPPED.load(Ordering::SeqCst);
    let mut stream = TcpStream::connect(address).await?;

    stream
        .write_all(b"GET /?case=stream HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await?;

    let mut opened = Vec::new();
    let pid = tokio::time::timeout(EXCHANGE, async {
        let mut chunk = [0_u8; 512];

        loop {
            let read = stream.read(&mut chunk).await?;

            if read == 0 {
                return Err::<String, Box<dyn Error>>("the stream ended early".into());
            }

            opened.extend_from_slice(&chunk[..read]);

            let text = String::from_utf8_lossy(&opened);

            if let Some(pid) = text
                .split("data: open ")
                .nth(1)
                .and_then(|rest| rest.split_once('\n'))
            {
                return Ok(pid.0.to_owned());
            }
        }
    })
    .await??;

    // The client leaves only once the call reached the host, so the handler
    // has something to drop.
    wait_for("the handler of the streaming request starts", || {
        SLEEPS_STARTED.load(Ordering::SeqCst) > started
    })
    .await?;
    drop(stream);

    wait_for("the handler of the closed request is dropped", || {
        SLEEPS_DROPPED.load(Ordering::SeqCst) > dropped
    })
    .await?;

    let after = get(address, "/?case=closed-code").await?;

    assert_eq!(after["closed_code"], "9", "{after}");
    assert_eq!(after["pid"].to_string(), pid, "the worker was reused");

    Ok(())
}

/// A page works on after `fastcgi_finish_request()` while its client leaves
/// during the download: host control and host calls still answer.
async fn a_finished_page_calls_the_host_after_its_client_left(
    root: &Path,
    address: SocketAddr,
) -> TestResult {
    let (left, called) = (root.join("client-left"), root.join("finished-calls"));
    for file in [&left, &called] {
        let _ = fs::remove_file(file);
    }
    let mut stream = TcpStream::connect(address).await?;
    stream
        .write_all(b"GET /?case=finished HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await?;
    stream.read_exact(&mut [0_u8; 512]).await?;
    drop(stream);
    // The host sees the close before the page goes on.
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(&left, "")?;

    wait_for("the page calls the host", || called.exists()).await?;
    assert_eq!(fs::read_to_string(&called)?, "status|pong");

    Ok(())
}

/// (i) the same calls through `App::pool` behind a plain `axum::serve`.
async fn pooled_calls_behind_a_caller_owned_server(root: &Path) -> TestResult {
    let pool = app(root)?.pool().workers(1).start().await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let service = pool.service();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new()
                .fallback_service(service)
                .into_make_service_with_connect_info::<Connection>(),
        )
        .await
    });

    calls_return_bytes_and_name_their_failures(address).await?;
    server.abort();
    pool.control()
        .request_shutdown(ShutdownRequest::forced(None))
        .await?;
    pool.wait().await?;

    Ok(())
}

/// (j) one handler run per PHP call across four forked workers, and (p) host
/// control calls beside host calls on each of them.
async fn four_workers_count_once_and_share_host_control(root: &Path) -> TestResult {
    const REQUESTS: usize = 24;

    let server = app(root)?.serve("127.0.0.1:0").workers(4).start().await?;
    let address = server.local_address();
    let before = COUNTED.load(Ordering::SeqCst);
    let replies = futures_join(
        (0..REQUESTS)
            .map(|_| {
                tokio::spawn(async move {
                    get(address, "/?case=count")
                        .await
                        .map_err(|error| error.to_string())
                })
            })
            .collect(),
    )
    .await?;
    let mut counted: Vec<u64> = replies
        .iter()
        .map(|reply| {
            reply["count"]
                .as_str()
                .and_then(|count| count.parse().ok())
                .unwrap_or(0)
        })
        .collect();

    counted.sort_unstable();

    assert_eq!(COUNTED.load(Ordering::SeqCst), before + REQUESTS);
    assert_eq!(
        counted,
        ((before + 1) as u64..=(before + REQUESTS) as u64).collect::<Vec<_>>()
    );

    let controls = futures_join(
        (0..8)
            .map(|_| {
                tokio::spawn(async move {
                    get(address, "/?case=control")
                        .await
                        .map_err(|error| error.to_string())
                })
            })
            .collect(),
    )
    .await?;

    for control in controls {
        assert_eq!(control["status"], "status", "{control}");
        assert_eq!(control["echo"], true, "{control}");
        assert_eq!(control["again"], "status", "{control}");
    }

    server.shutdown(ShutdownRequest::forced(None)).await?;

    Ok(())
}

/// (o) under fork, a worker killed mid-call is replaced, and the replacement,
/// another process, calls again.
async fn a_replaced_worker_calls_again(root: &Path) -> TestResult {
    let server = app(root)?.serve("127.0.0.1:0").workers(1).start().await?;
    let address = server.local_address();
    let first = get(address, "/?case=bytes").await?["pid"].clone();
    let killed = exchange(address, "/?case=kill").await?;

    assert!(!killed.starts_with("HTTP/1.1 200"), "{killed}");

    let replacement = tokio::time::timeout(EXCHANGE, async {
        loop {
            if let Ok(reply) = get(address, "/?case=bytes").await {
                return reply;
            }

            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;

    assert_ne!(replacement["pid"], first, "{replacement}");
    assert_eq!(
        replacement["reply"],
        hex(&(0..=u8::MAX).collect::<Vec<_>>())
    );
    server.shutdown(ShutdownRequest::forced(None)).await?;

    Ok(())
}

/// (g) a worker built without the extension announces another fingerprint.
async fn a_worker_without_the_extension_is_refused(root: &Path) -> TestResult {
    fs::write(root.join(BARE_MARKER), "")?;

    let refused = app(root)?.serve("127.0.0.1:0").start().await;

    fs::remove_file(root.join(BARE_MARKER))?;

    let error = refused
        .err()
        .ok_or("a worker without host calls was accepted")?;
    let text = error.to_string();

    assert!(text.contains("host-calls@1.0.0"), "{text}");
    assert!(text.contains("Register the same"), "{text}");

    Ok(())
}

/// (l) PHP run in this process has no host port, so the call throws `no_port`.
fn in_process_has_no_port(root: &Path) -> TestResult {
    let registered = ExtensionSet::new().add(Calls).build()?;
    let process = ripht::advanced::extension::EngineProcess::enter(registered)?;

    process.start(ripht::advanced::execution::SapiConfig::new())?;

    let response = App::discover(root)?.get("/?case=no-port").send()?;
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

async fn futures_join(
    tasks: Vec<tokio::task::JoinHandle<Result<Value, String>>>,
) -> TestResult<Vec<Value>> {
    let mut replies = Vec::with_capacity(tasks.len());

    for task in tasks {
        replies.push(task.await??);
    }

    Ok(replies)
}

async fn wait_for(what: &str, done: impl Fn() -> bool) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(10);

    while !done() {
        if Instant::now() > deadline {
            return Err(format!("timed out: {what}").into());
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    Ok(())
}

/// Ends a worker this test started, which asked to be killed.
#[cfg(unix)]
fn kill(pid: u32) {
    // SAFETY: `kill` reads only its two integers.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
}

/// Ends a worker this test started, which asked to be killed.
#[cfg(windows)]
fn kill(pid: u32) {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

    // SAFETY: `OpenProcess` reads only its arguments, and the handle it returns
    // is used once and closed here.
    unsafe {
        let process = OpenProcess(PROCESS_TERMINATE, FALSE, pid);
        if !process.is_null() {
            TerminateProcess(process, 1);
            CloseHandle(process);
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn get(address: SocketAddr, path: &str) -> TestResult<Value> {
    let response = exchange(address, path).await?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("no response body: {response}"))?;

    if !head.starts_with("HTTP/1.1 200") {
        return Err(format!("{path}: {head}").into());
    }

    Ok(serde_json::from_str(body)?)
}

async fn exchange(address: SocketAddr, path: &str) -> TestResult<String> {
    tokio::time::timeout(EXCHANGE, async {
        let mut stream = TcpStream::connect(address).await?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");

        stream.write_all(request.as_bytes()).await?;

        let mut response = Vec::new();

        stream.read_to_end(&mut response).await?;

        Ok(String::from_utf8_lossy(&response).into_owned())
    })
    .await?
}

fn write_app(root: &Path) -> std::io::Result<()> {
    let public: PathBuf = root.join("public");

    fs::create_dir_all(&public)?;
    fs::write(root.join("composer.json"), "{}")?;
    fs::write(public.join("index.php"), SCRIPT)
}

const SCRIPT: &str = r#"<?php

declare(strict_types=1);

use function Ripht\Host\Native\call;

function failure(callable $call): array
{
    try {
        return ['reply' => bin2hex($call())];
    } catch (\RuntimeException $failure) {
        return ['code' => $failure->getCode(), 'message' => $failure->getMessage()];
    }
}

$closed = dirname(__DIR__) . '/closed-code';
$case = $_GET['case'] ?? '';

if ($case === 'stream') {
    header('Content-Type: text/event-stream');
    echo 'data: open ' . getmypid() . "\n\n";
    flush();

    try {
        call('sleep', '30', 20.0);
        file_put_contents($closed, 'none');
    } catch (\RuntimeException $failure) {
        file_put_contents($closed, (string) $failure->getCode());
    }

    echo "data: done\n\n";

    return;
}

if ($case === 'finished') {
    echo str_repeat('x', 16 << 20);
    fastcgi_finish_request();
    $root = dirname(__DIR__);
    while (!is_file($root . '/client-left')) {
        usleep(1000);
        clearstatcache();
    }
    $status = ripht_host_status()['outcome'];
    $reply = failure(fn () => call('echo', 'pong'));
    file_put_contents($root . '/calls', $status . '|' . ($reply['message'] ?? hex2bin($reply['reply'])));
    rename($root . '/calls', $root . '/finished-calls');

    return;
}

header('Content-Type: application/json');

$all = implode('', array_map('chr', range(0, 255)));
$mebibyte = str_repeat("\xff", 1024 * 1024);

$result = match ($case) {
    'bytes' => failure(fn () => call('echo', $all)),
    'mebibyte' => ['same' => call('echo', $mebibyte) === $mebibyte],
    'over' => failure(fn () => call('echo', $mebibyte . 'x')),
    'fails', 'panics', 'panics-first' => failure(fn () => call($case)),
    'unknown' => failure(fn () => call('no-such-call')),
    'invalid-name' => failure(fn () => call('Bad Name')),
    'names' => [
        'exists' => function_exists('Ripht\Host\Native\call'),
        'reply' => \ripht\host\native\CALL('echo', 'case-blind'),
        'extra' => (function (): string {
            try {
                return call('echo', 'x', 1.0, 'extra');
            } catch (\ArgumentCountError $error) {
                return $error->getMessage();
            }
        })(),
    ],
    'timeout' => (function (): array {
        $started = hrtime(true);
        $failed = failure(fn () => call('sleep', '3', timeout: 0.5));

        return $failed + ['elapsed_ms' => (hrtime(true) - $started) / 1e6];
    })(),
    'time-limit' => (function (): array {
        set_time_limit(1);

        return failure(fn () => call('sleep', '5')) + ['finished' => true];
    })(),
    'closed-code' => ['closed_code' => is_file($closed) ? file_get_contents($closed) : null],
    'count' => ['count' => call('count')],
    'control' => [
        'status' => ripht_host_status()['outcome'],
        'echo' => call('echo', $mebibyte) === $mebibyte,
        'again' => ripht_host_status()['outcome'],
    ],
    'kill' => failure(fn () => call('kill', (string) getmypid())),
    'no-port' => failure(fn () => call('echo', 'x')),
    default => ['case' => $case],
};

echo json_encode($result + ['pid' => getmypid()], JSON_THROW_ON_ERROR);
"#;
