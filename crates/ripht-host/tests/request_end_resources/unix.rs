use std::error::Error;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ripht_host::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpRequestPayload, PhpResponseEvent, PoolConfig,
    ResolverConfig, RuntimeAdapter, RuntimeError, ServeResolver, ShutdownRequest, WorkerCommand,
    WorkerControlAction, WorkerCount, WorkerRequestControl, WorkerState, host_router,
    project_request, serve_router,
};
use ripht_php_sapi::{Engine, SapiConfig};
use ripht_php_worker::{
    PhpWorker, WorkerEngine, WorkerRuntimeIdentity, WorkerRuntimeIdentityError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

type Outcome<T = ()> = Result<T, Box<dyn Error>>;
type ControlSlot = Arc<Mutex<Option<WorkerRequestControl>>>;

/// A descriptor left open by each request shows in the second cycle.
const CYCLES: usize = 10;
const MARKERS: [&str; 4] = ["shutdown", "destructor", "ready", "release"];
/// No passing test reaches it.
const LIMIT: Duration = Duration::from_secs(30);

const ENDS: [&str; 9] = [
    "normal",
    "exit",
    "exception",
    "fatal",
    "redeclare",
    "memory",
    "deadline",
    "cancel",
    "finish",
];

#[derive(Clone, Deserialize, Serialize)]
struct TestInit;

/// Collects the body and hands each request's control to the test.
struct PhpAdapter {
    body: Vec<u8>,
    control: ControlSlot,
}

impl RuntimeAdapter<DynamicRequest> for PhpAdapter {
    type Payload = PhpRequestPayload;
    type Response = Vec<u8>;

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn accepts_control(&self) -> bool {
        true
    }

    fn control(&mut self, control: WorkerRequestControl) -> Result<(), RuntimeError> {
        *self.control.lock().expect("control slot") = Some(control);
        Ok(())
    }

    fn emit(&mut self, event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if let PhpResponseEvent::Body { bytes } = event {
            self.body.extend_from_slice(bytes);
        }
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(self.body)
    }
}

struct Served {
    runtime: Arc<HostRuntime<TestInit, PhpRequestPayload>>,
    address: std::net::SocketAddr,
    control: ControlSlot,
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<()>,
}

impl Served {
    async fn start(root: &Path, max_requests: u32, timeout: Duration) -> Outcome<Self> {
        let command = WorkerCommand::new(std::env::current_exe()?)?.arg("--worker");
        let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .queue(NonZeroU32::MIN)
            .max_requests(NonZeroU32::new(max_requests).ok_or("max_requests is zero")?)
            .request_timeout(timeout)
            .startup_timeout(LIMIT)
            .shutdown_grace(Duration::from_millis(50))
            .build()?;
        let resolver = ServeResolver::new(root, &ResolverConfig::default())?;
        let runtime =
            Arc::new(HostRuntime::start(config, vec![command], TestInit, resolver).await?);
        let control = ControlSlot::default();
        let slot = Arc::clone(&control);
        let router = host_router(
            Arc::clone(&runtime),
            move || PhpAdapter {
                body: Vec::new(),
                control: Arc::clone(&slot),
            },
            HostRouterConfig::new(NonZeroUsize::new(1024).ok_or("body limit")?),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (shutdown, signal) = oneshot::channel();
        let server = tokio::spawn(serve_router(listener, router, async move {
            let _ = signal.await;
        }));

        Ok(Self {
            runtime,
            address,
            control,
            shutdown,
            server,
        })
    }

    /// The worker's process id once it has finished every request.
    async fn idle_worker(&self) -> Outcome<Pid> {
        let pid = wait_for("the worker never became idle", || {
            let snapshot = self.runtime.snapshot()?;
            let worker = snapshot.workers().first().ok_or("the pool has no worker")?;
            Ok((worker.state == WorkerState::Idle).then_some(worker.pid))
        })
        .await?;

        Ok(Pid::from_u32(pid.ok_or("the worker has no process")?))
    }

    async fn idle_worker_descriptors(&self) -> Outcome<usize> {
        let pid = self.idle_worker().await?;
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing(),
        );

        Ok(system
            .process(pid)
            .and_then(|process| process.open_files())
            .ok_or("the worker's descriptors are unreadable")?)
    }

    async fn get(&self, target: &str) -> Outcome<(u16, Vec<u8>)> {
        let mut stream = tokio::net::TcpStream::connect(self.address).await?;
        let head = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(head.as_bytes()).await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        let split = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .ok_or("the response has no end of headers")?;
        let status = response.get(9..12).ok_or("the response has no status")?;
        let status = std::str::from_utf8(status)?.parse()?;

        Ok((status, response[split + 4..].to_vec()))
    }

    /// What `request_end_probe.php` reports.
    async fn probe(&self, dir: &Path) -> Outcome<Value> {
        let (status, body) = self
            .get(&format!("/request_end_probe.php?dir={}", dir.display()))
            .await?;

        serde_json::from_slice(&body).map_err(|error| {
            let body = String::from_utf8_lossy(&body);
            format!("status {status}, not JSON ({error}): {body}").into()
        })
    }

    async fn cancel_when_ready(&self, dir: &Path) -> Outcome {
        wait_for("the hold never became ready", || {
            Ok(dir.join("ready").exists().then_some(()))
        })
        .await?;
        let control = wait_for("the hold never received its control", || {
            Ok(self.control.lock().expect("control slot").take())
        })
        .await?;
        Ok(control.send(WorkerControlAction::HostAbort).await?)
    }

    async fn stop(self) -> Outcome {
        let _ = self.shutdown.send(());
        self.server.await?;
        self.runtime
            .shutdown(ShutdownRequest::forced(Some("test complete".to_string())))
            .await?;

        Ok(())
    }
}

pub(super) fn main() -> Outcome {
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        return worker();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(prove_request_ends())
}

fn worker() -> Outcome {
    Engine::configure(SapiConfig::new())?;
    PhpWorker::new(|_init: TestInit| {
        Engine::start().expect("engine starts");
        Ok::<_, WorkerRuntimeIdentityError>(WorkerEngine::new(WorkerRuntimeIdentity::try_new(
            "fixture:request-end",
            "fixture",
            Vec::new(),
        )?))
    })
    .serve()?;

    Ok(())
}

async fn prove_request_ends() -> Outcome {
    let root = tempfile::tempdir()?;
    let public = root.path().join("public");
    std::fs::create_dir(&public)?;
    std::fs::write(public.join("index.php"), "<?php")?;
    std::fs::write(
        public.join("request_end_hold.php"),
        include_str!("../../../ripht-php-sapi/tests/php_scripts/request_end_hold.php"),
    )?;
    std::fs::write(
        public.join("request_end_probe.php"),
        include_str!("../../../ripht-php-sapi/tests/php_scripts/request_end_probe.php"),
    )?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;

    for end in ENDS {
        // Every deadline cycle takes the whole timeout.
        let (timeout, cycles) = if end == "deadline" {
            (Duration::from_secs(3), 3)
        } else {
            (LIMIT, CYCLES)
        };
        let served = Served::start(root.path(), u32::MAX, timeout).await?;
        let dir = tempfile::tempdir()?;
        let mut worker_descriptors = None;
        let mut host_fewest: Option<Vec<String>> = None;

        for cycle in 0..cycles {
            cycle_once(&served, end, dir.path(), &listener, true).await?;
            let worker = served.idle_worker_descriptors().await?;
            assert_eq!(
                *worker_descriptors.get_or_insert(worker),
                worker,
                "{end} cycle {cycle}: worker descriptors"
            );
            let host = settled_host_descriptors(host_fewest.as_deref()).await?;
            if let Some(fewest) = &host_fewest {
                let extra: Vec<&String> = host
                    .iter()
                    .filter(|open| !fewest.iter().any(|before| same_descriptor(before, open)))
                    .collect();
                assert!(
                    host.len() <= fewest.len(),
                    "{end} cycle {cycle}: the host holds descriptors no earlier cycle left open: {extra:?}"
                );
            }
            if host_fewest
                .as_ref()
                .is_none_or(|fewest| host.len() < fewest.len())
            {
                host_fewest = Some(host);
            }
        }

        served.stop().await?;
    }

    let recycling = Served::start(root.path(), 1, LIMIT).await?;
    let dir = tempfile::tempdir()?;
    for end in ENDS.into_iter().filter(|&end| end != "deadline") {
        cycle_once(&recycling, end, dir.path(), &listener, false).await?;
    }
    recycling.stop().await?;

    early_finish_holds_the_worker(root.path(), &listener).await?;

    eprintln!("request_end_resources: {} ends passed", ENDS.len());
    Ok(())
}

/// Runs one hold and its probe, asserting what the probe finds.
///
/// `keeps_worker` says the probe should run in the hold's process; a worker
/// that `max_requests` recycles after the hold never does.
async fn cycle_once(
    served: &Served,
    end: &str,
    dir: &Path,
    listener: &TcpListener,
    keeps_worker: bool,
) -> Outcome {
    for marker in MARKERS {
        let _ = std::fs::remove_file(dir.join(marker));
    }

    *served.control.lock().expect("control slot") = None;
    let port = listener.local_addr()?.port();
    let target = format!(
        "/request_end_hold.php?end={end}&dir={}&port={port}",
        dir.display()
    );
    let hold = served.get(&target);
    let (status, body) = if end == "cancel" {
        let (hold, canceled) = tokio::join!(hold, served.cancel_when_ready(dir));
        canceled?;
        // The response shows the script met the cancel; only then may it end.
        std::fs::write(dir.join("release"), "")?;
        hold?
    } else {
        hold.await?
    };
    assert_hold_ended(end, status, &body);
    assert_socket_closed(listener).await?;
    // The probe's time does not include the start of a killed worker's replacement.
    served.idle_worker().await?;

    let state = served
        .probe(dir)
        .await
        .map_err(|error| format!("{end} probe: {error}"))?;
    let hold_pid: u32 = std::fs::read_to_string(dir.join("ready"))?.parse()?;
    let killed = end == "deadline";
    let same_worker = keeps_worker && !killed;
    let context = format!("{end} (same worker: {same_worker}): {state}");

    assert_eq!(state["write_lock"], "free", "{context}");
    assert_eq!(state["cedar_rows"], 0, "{context}");
    assert_eq!(state["flock"], true, "{context}");
    assert_eq!(state["persistent_in_transaction"], false, "{context}");
    assert_eq!(state["persistent_reused"], same_worker, "{context}");
    assert_eq!(state["pine_rows"], 0, "{context}");
    assert_eq!(state["output_buffers"], 0, "{context}");
    assert_eq!(state["pid"] == hold_pid, same_worker, "{context}");
    assert_eq!(dir.join("shutdown").exists(), !killed, "{context}");
    assert_eq!(
        dir.join("destructor").exists(),
        !killed && !matches!(end, "memory" | "redeclare"),
        "{context}"
    );

    Ok(())
}

/// `fastcgi_finish_request()` responds to the client while the script runs on, and
/// the next request waits until the script ends.
async fn early_finish_holds_the_worker(root: &Path, listener: &TcpListener) -> Outcome {
    let served = Served::start(root, u32::MAX, LIMIT).await?;
    let dir = tempfile::tempdir()?;
    let dir = dir.path();
    let port = listener.local_addr()?.port();
    let (status, body) = served
        .get(&format!(
            "/request_end_hold.php?end=finish_and_wait&dir={}&port={port}",
            dir.display()
        ))
        .await?;
    let body = String::from_utf8_lossy(&body);

    assert_eq!((status, &*body), (200, "held"));
    assert!(
        !dir.join("shutdown").exists(),
        "the script ended before its client received a response"
    );

    let (probe, released) = tokio::join!(served.probe(dir), async {
        wait_for("the second request never waited for the worker", || {
            Ok((served.runtime.snapshot()?.queued() == 1).then_some(()))
        })
        .await?;
        assert!(!dir.join("shutdown").exists(), "the script ended early");
        std::fs::write(dir.join("release"), "")?;
        Outcome::Ok(())
    });
    released?;
    let state = probe?;
    let hold_pid: u32 = std::fs::read_to_string(dir.join("ready"))?.parse()?;

    assert_eq!(state["pid"], hold_pid, "{state}");
    assert_eq!(state["write_lock"], "free", "{state}");
    assert!(dir.join("shutdown").exists(), "the script never ended");
    assert_socket_closed(listener).await?;

    served.stop().await
}

/// Proves the hold ended the way its name says.
fn assert_hold_ended(end: &str, status: u16, body: &[u8]) {
    let body = String::from_utf8_lossy(body);
    let (expected_status, expected_body) = match end {
        "exception" => (500, "Uncaught RuntimeException"),
        "fatal" => (500, "Call to undefined function"),
        "redeclare" => (500, "Cannot redeclare function"),
        "memory" => (500, "Allowed memory size"),
        "deadline" => (504, ""),
        "cancel" => (503, ""),
        _ => (200, "held"),
    };

    assert_eq!(status, expected_status, "{end} hold: {body}");
    assert!(body.contains(expected_body), "{end} hold: {body}");
}

/// The host's open descriptors as `fd=target`, read once they stop
/// changing and are no more than `fewest`, or after [`LIMIT`]. A connection the host
/// responded to can still be open for a moment after its client reads the end of
/// the response.
async fn settled_host_descriptors(fewest: Option<&[String]>) -> Outcome<Vec<String>> {
    let until = Instant::now() + LIMIT;
    let mut previous = host_descriptors()?;
    loop {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let current = host_descriptors()?;
        let steady = current.len() == previous.len();
        let within = fewest.is_none_or(|fewest| current.len() <= fewest.len());
        if (steady && within) || Instant::now() > until {
            return Ok(current);
        }
        previous = current;
    }
}

fn host_descriptors() -> Outcome<Vec<String>> {
    let mut open = Vec::new();
    for entry in std::fs::read_dir("/dev/fd")? {
        let entry = entry?;
        let target = std::fs::read_link(entry.path())
            .map(|target| target.display().to_string())
            .unwrap_or_default();
        open.push(format!("{}={target}", entry.file_name().to_string_lossy()));
    }
    Ok(open)
}

/// Whether two `fd=target` entries name one descriptor number.
fn same_descriptor(left: &str, right: &str) -> bool {
    left.split('=').next() == right.split('=').next()
}

async fn assert_socket_closed(listener: &TcpListener) -> Outcome {
    let (mut connection, _) = tokio::time::timeout(LIMIT, listener.accept())
        .await
        .map_err(|_| "the hold never connected")??;
    let mut byte = [0_u8; 1];
    let read = tokio::time::timeout(LIMIT, connection.read(&mut byte))
        .await
        .map_err(|_| "the hold's socket is still open")??;
    assert_eq!(read, 0, "the hold wrote to its socket");

    Ok(())
}

/// Calls `ready` until it returns a value, or fails with `missed` after [`LIMIT`].
async fn wait_for<T>(missed: &str, mut ready: impl FnMut() -> Outcome<Option<T>>) -> Outcome<T> {
    let until = Instant::now() + LIMIT;
    loop {
        if let Some(value) = ready()? {
            return Ok(value);
        }
        if Instant::now() > until {
            return Err(missed.into());
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}
