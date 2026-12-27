//! Real `serve` scenarios for the host-control extension.
//!
//! This binary is its own PHP worker: the runtime bundle copies the test
//! executable, and a worker start re-enters `main`. It runs without the libtest
//! harness, so the process exit code is the result. The environment the host
//! passes to its workers picks the extension set the worker registers and names
//! a directory where each worker records its process id.

mod support;

use std::error::Error;
use std::fs;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ripht::EnvVars;
use ripht::advanced::extension::HostControlExtension;
use ripht::advanced::runtime::RuntimeError;
use ripht::advanced::serve::{PoolConfig, ServeBuilder, WorkerCount};
use ripht::app::RuntimeIdentity;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use ripht::{App, PhpBuild, ServeError, ServeErrorKind, ShutdownPhase};
use serde_json::{Value, json};
use tempfile::TempDir;

use support::serve_fixture::{PHP_VERSION, request, response_body, stop, write_runtime_bundle};

/// The worker environment key that selects the extension set the worker
/// registers.
const WORKER_MODE_ENV: &str = "RIPHT_TEST_WORKER_MODE";

/// The worker mode that registers no extension.
const BARE_WORKER: &str = "bare";

/// The worker mode that registers the host control extension.
const HOST_CONTROL_WORKER: &str = "host-control";

/// The worker environment key naming the directory where each worker records
/// its process id as an empty file named after it.
const PID_DIR_ENV: &str = "RIPHT_TEST_PID_DIR";

/// How long a pool waits for one worker to announce itself.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(50);

/// How long `start` may take before the test calls it hung.
///
/// Longer than `STARTUP_TIMEOUT`, so a pool that gives up reports its own
/// startup error first.
const START_BOUND: Duration = Duration::from_secs(60);

/// How long one HTTP exchange may take.
const REQUEST_BOUND: Duration = Duration::from_secs(20);

/// How long a recycled worker may take to be replaced and serve a request.
const RECYCLE_BOUND: Duration = Duration::from_secs(30);

/// How long the listener may take to refuse connections after a drain.
const LISTENER_BOUND: Duration = Duration::from_secs(15);

/// How long the whole server may take to stop after a drain.
const STOP_BOUND: Duration = Duration::from_secs(30);

/// How long a stopped worker process may take to disappear.
const REAP_BOUND: Duration = Duration::from_secs(5);

/// How long the pool waits for admitted work after a drain.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);

/// Declares the native capability and registers nothing, so a host that lists it
/// expects a worker that links an extension named `hello`.
struct Hello;

impl EngineExtension for Hello {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("hello").expect("the extension name is valid"),
            ONE,
        )
        .declares(Capability::PhpNative)
    }

    fn register(&self, _registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        Ok(())
    }
}

fn host_control() -> Result<RegisteredExtensions, ExtensionError> {
    ExtensionSet::default()
        .extension(HostControlExtension)
        .build()
}

fn hello() -> Result<RegisteredExtensions, ExtensionError> {
    ExtensionSet::default().extension(Hello).build()
}

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::advanced::serve::is_worker_process() {
        return run_worker();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

/// Runs the worker half, registering the extension set the host selected.
fn run_worker() -> Result<(), Box<dyn Error>> {
    if let Some(directory) = std::env::var_os(PID_DIR_ENV) {
        fs::write(
            Path::new(&directory).join(std::process::id().to_string()),
            b"",
        )?;
    }

    let bare = std::env::var_os(WORKER_MODE_ENV).is_some_and(|mode| mode == BARE_WORKER);
    let extensions = if bare {
        RegisteredExtensions::default()
    } else {
        host_control()?
    };

    Ok(ripht::advanced::serve::run_application_worker_with(
        &extensions,
    )?)
}

async fn run() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;

    shares_one_server_across_status_clamp_and_recycle(&fixture).await?;
    drains_the_host_and_leaves_no_worker(&fixture).await?;
    refuses_a_worker_with_another_extension_fingerprint(&fixture).await?;

    Ok(())
}

/// One application and one runtime bundle that every scenario serves.
struct Fixture {
    _temp: TempDir,
    application_root: PathBuf,
    runtime_root: PathBuf,
    fingerprint: String,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let temp = TempDir::new()?;
        let application_root = temp.path().join("application");
        let runtime_root = temp.path().join("runtime");

        write_application(&application_root)?;

        let fingerprint = write_runtime_bundle(&runtime_root, &std::env::current_exe()?)?;

        Ok(Self {
            _temp: temp,
            application_root,
            runtime_root,
            fingerprint,
        })
    }

    /// Starts a builder for the fixture application whose workers register
    /// according to `mode` and record their process ids in `pids`.
    fn builder(
        &self,
        pool: PoolConfig,
        mode: &str,
        pids: &PidDirectory,
    ) -> Result<ServeBuilder, Box<dyn Error>> {
        let bundle = PhpBuild::open(&self.runtime_root)?;
        let runtime = RuntimeIdentity::new(PHP_VERSION, self.fingerprint.clone())?;
        let pids_text = pids.path().to_string_lossy().into_owned();

        let env_vars = EnvVars::builder().values(
            "test",
            [(WORKER_MODE_ENV, mode), (PID_DIR_ENV, pids_text.as_str())],
        );

        let application = ripht::advanced::app::plan(
            App::discover(&self.application_root)?,
            env_vars.build()?,
            runtime,
        )?;
        let address = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));

        Ok(ripht::advanced::serve::serve(application, bundle)
            .pool(pool)
            .bind(address))
    }
}

/// A directory of empty files, one per process that ever started PHP, named by
/// process id: each executed worker, or the template forked workers come from.
struct PidDirectory(TempDir);

impl PidDirectory {
    fn new() -> io::Result<Self> {
        TempDir::new().map(Self)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn pids(&self) -> io::Result<Vec<u32>> {
        let mut pids = Vec::new();

        for entry in fs::read_dir(self.path())? {
            let name = entry?.file_name();

            if let Some(pid) = name.to_str().and_then(|text| text.parse().ok()) {
                pids.push(pid);
            }
        }

        pids.sort_unstable();

        Ok(pids)
    }
}

/// The pool every scenario starts: default restart policy, `workers` slots.
fn pool(workers: u32, shutdown_grace: Duration) -> Result<PoolConfig, Box<dyn Error>> {
    let workers = NonZeroU32::new(workers).ok_or("a pool needs a worker")?;

    Ok(PoolConfig::builder(WorkerCount::Fixed(workers))
        .startup_timeout(STARTUP_TIMEOUT)
        .shutdown_grace(shutdown_grace)
        .build()?)
}

/// Serves the scenarios that leave the host running: the typed status array,
/// the execution-time clamp, and the recycle of the requesting worker.
///
/// They share one single-worker server, in an order that keeps each result
/// attributable: a recycle replaces the worker, so it runs last.
async fn shares_one_server_across_status_clamp_and_recycle(
    fixture: &Fixture,
) -> Result<(), Box<dyn Error>> {
    let pids = PidDirectory::new()?;
    let extensions = host_control()?;
    let builder = fixture
        .builder(
            pool(1, Duration::from_secs(10))?,
            HOST_CONTROL_WORKER,
            &pids,
        )?
        .extensions(&extensions);
    let server = within(
        START_BOUND,
        "start with the host control extension",
        builder.start(),
    )
    .await??;
    let address = server.local_address();
    let control = server.control();

    let outcome = async {
        reports_the_typed_status_array(address).await?;
        stops_short_of_the_execution_time_limit(address).await?;
        refuses_an_argument_and_sends_nothing(address).await?;
        recycles_only_the_requesting_worker(address, &pids).await
    }
    .await;

    stop(server, control).await?;

    outcome
}

/// PHP sees a typed array, with the counts a leased single-worker pool has and
/// no key that names a process, generation, slot, or cursor.
async fn reports_the_typed_status_array(address: SocketAddr) -> Result<(), Box<dyn Error>> {
    let reply = get_json(address, "/?case=status").await?;
    let status = &reply["status"];

    println!("engine_host_control: status array {status}");

    expect_keys(
        status,
        &[
            "outcome",
            "phase",
            "admits_work",
            "queued",
            "workers",
            "background_failures",
        ],
    )?;
    expect_keys(
        &status["workers"],
        &[
            "starting",
            "idle",
            "leased",
            "draining",
            "stopping",
            "unavailable",
            "dead",
        ],
    )?;
    expect(status["outcome"] == "status", "outcome is status")?;
    expect(status["phase"] == "running", "phase is running")?;
    expect(status["admits_work"] == true, "the host admits work")?;
    expect(
        status["workers"]["leased"].as_u64() >= Some(1),
        "the requesting worker is leased",
    )?;
    expect(status["queued"].is_u64(), "queued is an integer")?;
    expect(
        status["background_failures"].is_u64(),
        "background_failures is an integer",
    )?;

    let mut every_key = Vec::new();

    collect_keys(status, &mut every_key);

    for key in &every_key {
        for forbidden in ["pid", "generation", "slot", "cursor", "identity"] {
            expect(
                !key.contains(forbidden),
                &format!("the key {key} names {forbidden}"),
            )?;
        }
    }

    expect(
        reply["parameters"] == 0,
        "ripht_host_status takes no parameters",
    )?;
    expect(
        reply["returns"] == "array",
        "ripht_host_status declares an array return type",
    )?;

    println!("engine_host_control: status typed array, no identity keys, argument-free ok");

    Ok(())
}

/// A request with a one-second limit that polls the host is refused, without
/// anything being sent, once 50 milliseconds or less of its limit remains, and
/// the worker outlives the limit.
///
/// The polling native never parks: a status call answers from a snapshot in
/// microseconds, so PHP's own timeout can only end the script with an error,
/// never the process. The same script then asks for a recycle and a drain inside
/// the refusal window. If either were sent, the worker would be replaced or the
/// server would shut down, and the checks after the script would fail.
async fn stops_short_of_the_execution_time_limit(
    address: SocketAddr,
) -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    let reply = get_json(address, "/?case=clamp").await?;
    let elapsed = started.elapsed();

    println!("engine_host_control: clamp reply {reply} in {elapsed:?}");

    let unavailable = json!({"outcome": "unavailable", "reason": "execution_time"});

    if cfg!(target_os = "macos") {
        // The engine measures the limit in wall time here, so a loop of fast
        // calls reaches the margin before the limit passes.
        expect(
            reply["refused"] == unavailable,
            "the status call was refused near the limit",
        )?;
        expect(
            reply["recycle"] == unavailable,
            "the recycle was refused near the limit",
        )?;
        expect(
            reply["drain"] == unavailable,
            "the drain was refused near the limit",
        )?;

        let seconds = reply["seconds"]
            .as_f64()
            .ok_or("the script reported no elapsed time")?;

        expect(
            seconds >= 0.9,
            &format!("the refusal came at {seconds} s, before the 1 s limit was nearly spent"),
        )?;
    }

    expect(
        reply["calls"].as_u64() > Some(1),
        "the loop polled the host",
    )?;

    let after = get_json(address, "/?case=status").await?;

    expect(
        after["pid"] == reply["pid"],
        "the same worker serves the next request, so no recycle ran",
    )?;
    expect(
        after["status"]["phase"] == "running" && after["status"]["admits_work"] == true,
        "the host still admits work, so no drain ran",
    )?;

    println!("engine_host_control: clamp refused near max_execution_time, worker survived ok");

    Ok(())
}

/// A call that passes an argument does not reach the host: PHP sees no
/// exception and receives the `internal_error` answer every native failure
/// leaves. The same request asks for a drain and a recycle with an argument each,
/// so the checks after it fail if either was sent.
async fn refuses_an_argument_and_sends_nothing(address: SocketAddr) -> Result<(), Box<dyn Error>> {
    let before = get_json(address, "/?case=status").await?;
    let reply = get_json(address, "/?case=args").await?;

    println!("engine_host_control: argument reply {reply}");

    let internal_error = json!({"outcome": "unavailable", "reason": "internal_error"});

    expect(
        reply["threw"] == false,
        "PHP raised no exception for the extra argument",
    )?;

    for function in ["status", "drain", "recycle"] {
        expect(
            reply[function] == internal_error,
            &format!("ripht_host_{function}(1) returned the internal_error answer"),
        )?;
    }

    let after = get_json(address, "/?case=status").await?;

    expect(
        after["pid"] == before["pid"],
        "the same worker serves the next request, so no recycle ran",
    )?;
    expect(
        after["status"]["phase"] == "running" && after["status"]["admits_work"] == true,
        "the host still admits work, so no drain ran",
    )?;

    println!("engine_host_control: extra argument answered internal_error, nothing sent ok");

    Ok(())
}

/// A recycle is accepted, the request completes, and the next request is served
/// by a different worker process within a bound.
async fn recycles_only_the_requesting_worker(
    address: SocketAddr,
    pids: &PidDirectory,
) -> Result<(), Box<dyn Error>> {
    let first = get_json(address, "/?case=recycle").await?;
    let before = pid_of(&first)?;

    println!("engine_host_control: recycle reply {first}");

    expect(
        first["recycle"] == json!({"outcome": "accepted"}),
        "the recycle was accepted",
    )?;

    let started = Instant::now();
    let second = within(
        RECYCLE_BOUND,
        "the request after a recycle",
        get_json(address, "/?case=pid"),
    )
    .await??;
    let replaced_after = started.elapsed();
    let after = pid_of(&second)?;

    expect(
        after != before,
        "the next request ran in a different process",
    )?;

    let gone_after = all_gone(&[before], REAP_BOUND).await?;

    println!(
        "engine_host_control: recycle ok, worker {before} replaced by {after}; next request \
         served after {replaced_after:?}, old process gone {gone_after:?} later, \
         workers seen {:?}",
        pids.pids()?
    );

    Ok(())
}

/// A drain is accepted, a repeat in the same request reports the first outcome,
/// the listener refuses connections, the server reaches `Stopped`, and no worker
/// process remains.
async fn drains_the_host_and_leaves_no_worker(fixture: &Fixture) -> Result<(), Box<dyn Error>> {
    let pids = PidDirectory::new()?;
    let extensions = host_control()?;
    let builder = fixture
        .builder(pool(2, DRAIN_GRACE)?, HOST_CONTROL_WORKER, &pids)?
        .extensions(&extensions);
    let server = within(START_BOUND, "start for the drain scenario", builder.start()).await??;
    let address = server.local_address();
    let started = pids.pids()?;

    #[cfg(unix)]
    let workers = {
        expect(started.len() == 1, "one process started PHP")?;
        let forked = children(started[0])?;
        expect(forked.len() == 2, "two workers forked from it")?;
        [started, forked].concat()
    };
    #[cfg(windows)]
    let workers = {
        expect(started.len() == 2, "two workers started")?;
        started
    };

    let reply = get_json(address, "/?case=drain").await?;
    let drained = Instant::now();

    println!("engine_host_control: drain reply {reply}");

    expect(
        reply["first"] == json!({"outcome": "accepted"}),
        "the first drain was accepted",
    )?;
    expect(
        reply["second"] == reply["first"],
        "the repeat returned the first outcome",
    )?;

    let refused_after = listener_refuses(address).await?;
    let outcome = within(
        STOP_BOUND,
        "the server stopping after a drain",
        server.wait(),
    )
    .await?
    .map_err(|error| format!("waiting for the drained server: {error}"))?;
    let stopped_after = drained.elapsed();

    expect(
        outcome.snapshot.phase == ShutdownPhase::Stopped,
        "the drained server reached Stopped",
    )?;

    let gone_after = all_gone(&workers, REAP_BOUND).await?;

    println!(
        "engine_host_control: drain ok, listener refused after {refused_after:?}, server \
         stopped after {stopped_after:?}, workers {workers:?} gone {gone_after:?} later"
    );

    Ok(())
}

/// A host refuses a worker whose native extensions differ from its own, in
/// either direction, with a typed error, and leaves no worker process behind.
async fn refuses_a_worker_with_another_extension_fingerprint(
    fixture: &Fixture,
) -> Result<(), Box<dyn Error>> {
    // The host expects `hello`, the worker links nothing.
    refuses_the_worker(fixture, Some(hello()?), BARE_WORKER, "hello@1.0.0", "").await?;

    // The host expects nothing, the worker links the host control extension.
    refuses_the_worker(
        fixture,
        None,
        HOST_CONTROL_WORKER,
        "",
        "ripht-host-control@1.0.0",
    )
    .await?;

    // The host expects `hello`, the worker links another extension.
    refuses_the_worker(
        fixture,
        Some(hello()?),
        HOST_CONTROL_WORKER,
        "hello@1.0.0",
        "ripht-host-control@1.0.0",
    )
    .await
}

/// Starts a host that lists `extensions` (none when `None`) against a worker in
/// `mode`, and checks the refusal names `expected` and `actual`.
async fn refuses_the_worker(
    fixture: &Fixture,
    extensions: Option<RegisteredExtensions>,
    mode: &str,
    expected: &str,
    actual: &str,
) -> Result<(), Box<dyn Error>> {
    let pids = PidDirectory::new()?;
    let mut builder = fixture.builder(pool(1, Duration::from_secs(10))?, mode, &pids)?;

    if let Some(extensions) = &extensions {
        builder = builder.extensions(extensions);
    }

    let started = Instant::now();
    let outcome = within(
        START_BOUND,
        "start with a mismatched worker",
        builder.start(),
    )
    .await?;
    let elapsed = started.elapsed();
    let error = match outcome {
        Ok(_) => return Err("start succeeded with a mismatched worker".into()),
        Err(error) => error,
    };

    println!("engine_host_control: mismatch refused after {elapsed:?}: {error}");

    expect(
        error.kind() == ServeErrorKind::Host,
        "the refusal is a host error",
    )?;
    expect(
        error.to_string().contains("extension mismatch"),
        "the text names the mismatch",
    )?;
    expect(
        matches!(
            source_of::<RuntimeError>(&error),
            Some(RuntimeError::ExtensionMismatch { expected: wanted, actual: reported })
                if wanted == expected && reported == actual
        ),
        "the source chain holds the typed mismatch",
    )?;

    let workers = pids.pids()?;

    expect(workers.len() == 1, "one worker started before the refusal")?;

    let gone_after = all_gone(&workers, REAP_BOUND).await?;

    println!(
        "engine_host_control: fingerprint mismatch ok (expected {expected:?}, worker reported \
         {actual:?}), worker {workers:?} gone {gone_after:?} after the refusal"
    );

    Ok(())
}

/// Polls until connecting to `address` fails, and returns how long that took.
async fn listener_refuses(address: SocketAddr) -> Result<Duration, Box<dyn Error>> {
    let started = Instant::now();

    while started.elapsed() < LISTENER_BOUND {
        // Windows takes 2 s to refuse a connection to a closed local port.
        let attempt = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::TcpStream::connect(address),
        )
        .await;

        if matches!(attempt, Ok(Err(_))) {
            return Ok(started.elapsed());
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    Err(format!("the listener still accepted connections after {LISTENER_BOUND:?}").into())
}

/// Waits until no process in `pids` exists, and returns how long that took.
async fn all_gone(pids: &[u32], bound: Duration) -> Result<Duration, Box<dyn Error>> {
    let started = Instant::now();

    loop {
        let alive: Vec<u32> = pids.iter().copied().filter(|pid| exists(*pid)).collect();

        if alive.is_empty() {
            return Ok(started.elapsed());
        }

        if started.elapsed() >= bound {
            return Err(format!("worker processes {alive:?} remain after {bound:?}").into());
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The process ids whose parent is `pid`.
#[cfg(unix)]
fn children(pid: u32) -> Result<Vec<u32>, Box<dyn Error>> {
    let output = Command::new("pgrep")
        .arg("-P")
        .arg(pid.to_string())
        .output()?;

    Ok(String::from_utf8(output.stdout)?
        .lines()
        .map(str::parse)
        .collect::<Result<_, _>>()?)
}

/// Whether `pid` still runs: a process that ended can be opened while a handle
/// to it remains.
#[cfg(windows)]
fn exists(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    // SAFETY: `OpenProcess` reads only its arguments, and the handle it returns
    // is used once and closed here.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, FALSE, pid);
        if process.is_null() {
            return false;
        }
        let running = WaitForSingleObject(process, 0) == WAIT_TIMEOUT;
        CloseHandle(process);
        running
    }
}

/// Probes `pid` with signal 0, which delivers nothing.
#[cfg(unix)]
fn exists(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Requests `path` and parses the response body as JSON.
async fn get_json(address: SocketAddr, path: &str) -> Result<Value, Box<dyn Error>> {
    let response = within(REQUEST_BOUND, path, request(address, path)).await??;

    if !response.starts_with(b"HTTP/1.1 200") {
        return Err(format!(
            "{path} did not answer 200: {}",
            String::from_utf8_lossy(&response)
        )
        .into());
    }

    let body = response_body(&response)?;

    serde_json::from_slice(&body).map_err(|error| {
        format!(
            "{path} did not return JSON ({error}): {}",
            String::from_utf8_lossy(&body)
        )
        .into()
    })
}

fn pid_of(reply: &Value) -> Result<u32, Box<dyn Error>> {
    reply["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or_else(|| format!("{reply} carries no worker pid").into())
}

/// Fails unless `value` is an object with exactly `keys`, in that order.
fn expect_keys(value: &Value, keys: &[&str]) -> Result<(), Box<dyn Error>> {
    let found: Vec<&str> = value
        .as_object()
        .ok_or_else(|| format!("{value} is not an object"))?
        .keys()
        .map(String::as_str)
        .collect();

    expect(
        found == keys,
        &format!("the keys are {found:?}, expected {keys:?}"),
    )
}

/// Collects every object key in `value`, at any depth.
fn collect_keys(value: &Value, keys: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (key, inner) in fields {
                keys.push(key.clone());
                collect_keys(inner, keys);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect_keys(item, keys)),
        _ => {}
    }
}

fn expect(condition: bool, what: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(what.to_string().into())
    }
}

/// Runs `future` and fails with a timeout error naming `what` after `bound`.
async fn within<T>(bound: Duration, what: &str, future: impl Future<Output = T>) -> io::Result<T> {
    tokio::time::timeout(bound, future).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{what} did not finish within {bound:?}"),
        )
    })
}

/// Finds the first error of type `T` in the source chain of `error`.
fn source_of<T: Error + 'static>(error: &ServeError) -> Option<&T> {
    let mut source = error.source();

    while let Some(current) = source {
        if let Some(found) = current.downcast_ref::<T>() {
            return Some(found);
        }

        source = current.source();
    }

    None
}

fn write_application(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root.join("public"))?;
    fs::write(
        root.join("composer.json"),
        r#"{"name":"ripht/host-control-test"}"#,
    )?;
    fs::write(root.join("public/index.php"), APPLICATION)
}

/// The application: one script whose `case` query value picks the scenario.
///
/// The `args` case calls each function with an argument and reports whether PHP
/// threw.
///
/// The `clamp` case sets a one-second limit, polls the host until a call is
/// refused for lack of time, asks for a recycle and a drain inside that window,
/// and lifts the limit before it answers. The loop ends by itself at four
/// seconds, so a platform where the limit is not measured in wall time still
/// finishes.
const APPLICATION: &str = r#"<?php
switch ($_GET['case'] ?? '') {
    case 'status':
        $function = new ReflectionFunction('ripht_host_status');

        echo json_encode([
            'pid' => getmypid(),
            'status' => ripht_host_status(),
            'parameters' => $function->getNumberOfParameters(),
            'returns' => (string) $function->getReturnType(),
        ]);
        break;

    case 'pid':
        echo json_encode(['pid' => getmypid()]);
        break;

    case 'recycle':
        echo json_encode(['pid' => getmypid(), 'recycle' => ripht_host_recycle_worker()]);
        break;

    case 'drain':
        $first = ripht_host_drain();
        $second = ripht_host_drain();

        echo json_encode(['pid' => getmypid(), 'first' => $first, 'second' => $second]);
        break;

    case 'args':
        try {
            $answers = [
                'status' => ripht_host_status(1),
                'drain' => ripht_host_drain(1),
                'recycle' => ripht_host_recycle_worker(1),
            ];
            $threw = false;
        } catch (Throwable $error) {
            $answers = [];
            $threw = get_class($error);
        }

        echo json_encode(['pid' => getmypid(), 'threw' => $threw] + $answers);
        break;

    case 'clamp':
        ini_set('max_execution_time', '1');

        $start = microtime(true);
        $calls = 0;
        $refused = $recycle = $drain = null;

        while (microtime(true) - $start < 4.0) {
            $status = ripht_host_status();
            $calls++;

            if ($status['outcome'] === 'unavailable' && $status['reason'] === 'execution_time') {
                $refused = $status;
                $recycle = ripht_host_recycle_worker();
                $drain = ripht_host_drain();
                break;
            }
        }

        $seconds = microtime(true) - $start;

        set_time_limit(0);

        echo json_encode([
            'pid' => getmypid(),
            'calls' => $calls,
            'seconds' => $seconds,
            'refused' => $refused,
            'recycle' => $recycle,
            'drain' => $drain,
        ]);
        break;
}
"#;
