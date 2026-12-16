//! Workers forked from one template share the OPcache it created, end when it
//! ends, and are killed by their exact process.
//!
//! This binary is its own PHP worker. `--worker <0|1>` starts PHP with
//! `opcache.validate_timestamps` set to the argument; `--threaded-worker`
//! leaves a second thread running after PHP starts.

#![cfg(unix)]

use std::collections::BTreeSet;
use std::error::Error;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ripht_host::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpRequestPayload, PhpResponseEvent, PoolConfig,
    ProcessModel, ResolverConfig, RestartPolicy, RuntimeAdapter, RuntimeError, ServeResolver,
    ShutdownRequest, WorkerCommand, WorkerCount, WorkerState, host_router, project_request,
    serve_router,
};
use ripht_php_sapi::{Engine, SapiConfig};
use ripht_php_worker::{
    PhpWorker, WorkerEngine, WorkerRuntimeIdentity, WorkerRuntimeIdentityError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

type Outcome<T = ()> = Result<T, Box<dyn Error>>;

const WARM: &str = r#"<?php
$version = require __DIR__ . '/lib.php';
$status = opcache_get_status(false);
echo json_encode([
    'pid' => getmypid(),
    'version' => $version,
    'misses' => $status ? $status['opcache_statistics']['misses'] : null,
    'descriptors' => count(scandir('/dev/fd')),
]);
"#;

const HOLD: &str = r#"<?php
touch(__DIR__ . '/holding');
while (!file_exists(__DIR__ . '/release')) {
    usleep(1000);
}
echo getmypid();
"#;

const STRESS: &str = r#"<?php
spl_autoload_register(static function (string $class): void {
    require __DIR__ . '/src/' . substr($class, 7) . '.php';
});
if (isset($_GET['touch'])) {
    $file = __DIR__ . '/src/C' . (int) $_GET['touch'] . '.php';
    $staged = $file . '.' . getmypid();
    file_put_contents($staged, file_get_contents($file));
    touch($staged, time() + random_int(1, 1000));
    rename($staged, $file);
}
$names = [];
for ($i = 0; $i < 40; $i++) {
    $class = 'Stress\C' . $i;
    $names[] = (new $class())->name();
}
$stats = (opcache_get_status(false) ?: ['opcache_statistics' => []])['opcache_statistics'];
echo implode(',', $names), ' ', ($stats['oom_restarts'] ?? 0) + ($stats['hash_restarts'] ?? 0) + ($stats['manual_restarts'] ?? 0);
"#;

#[derive(Clone, Deserialize, Serialize)]
struct TestInit;

struct BodyAdapter(Vec<u8>);

impl RuntimeAdapter<DynamicRequest> for BodyAdapter {
    type Payload = PhpRequestPayload;
    type Response = Vec<u8>;

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if let PhpResponseEvent::Body { bytes } = event {
            self.0.extend_from_slice(bytes);
        }
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(self.0)
    }
}

struct Pool {
    workers: u32,
    max_requests: u32,
    request_timeout: Duration,
    process_model: ProcessModel,
    worker: &'static [&'static str],
}

impl Pool {
    fn forked(workers: u32) -> Self {
        Self {
            workers,
            max_requests: 1_000,
            request_timeout: Duration::from_secs(10),
            process_model: ProcessModel::Fork,
            worker: &["--worker", "1"],
        }
    }

    async fn start(self, root: &Path) -> Outcome<Served> {
        let command = WorkerCommand::new(std::env::current_exe()?)?.arg(self.worker[0]);
        let command = self.worker[1..]
            .iter()
            .fold(command, |command, arg| command.arg(arg));
        let config = PoolConfig::builder(WorkerCount::Fixed(
            NonZeroU32::new(self.workers).ok_or("no workers")?,
        ))
        .max_requests(NonZeroU32::new(self.max_requests).ok_or("max_requests is zero")?)
        .request_timeout(self.request_timeout)
        .startup_timeout(Duration::from_secs(10))
        .shutdown_grace(Duration::from_millis(50))
        .restart(RestartPolicy::OnCrash)
        .process_model(self.process_model)
        .build()?;
        let resolver = ServeResolver::new(root, &ResolverConfig::default())?;
        let commands = vec![command; self.workers as usize];
        let runtime = Arc::new(HostRuntime::start(config, commands, TestInit, resolver).await?);
        let router = host_router(
            Arc::clone(&runtime),
            || BodyAdapter(Vec::new()),
            HostRouterConfig::new(NonZeroUsize::new(1024).ok_or("body limit")?),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (shutdown, signal) = oneshot::channel();
        let server = tokio::spawn(serve_router(listener, router, async move {
            let _ = signal.await;
        }));

        Ok(Served {
            runtime,
            address,
            shutdown,
            server,
        })
    }
}

struct Served {
    runtime: Arc<HostRuntime<TestInit, PhpRequestPayload>>,
    address: std::net::SocketAddr,
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), RuntimeError>>,
}

impl Served {
    async fn get(&self, target: &str) -> Outcome<(u16, String)> {
        get(self.address, target).await
    }

    async fn json(&self, target: &str) -> Outcome<Value> {
        let (status, body) = self.get(target).await?;
        assert_eq!(status, 200, "{target}: {body}");

        serde_json::from_str(&body).map_err(|error| format!("{target}: {error}: {body}").into())
    }

    /// The pids of a pool whose every worker is idle and none is one of `old`.
    async fn idle_pids(&self, old: &BTreeSet<u32>) -> Outcome<BTreeSet<u32>> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = self.runtime.snapshot()?;
            let pids: BTreeSet<u32> = snapshot
                .workers()
                .iter()
                .filter(|worker| worker.state == WorkerState::Idle)
                .filter_map(|worker| worker.pid)
                .collect();
            if pids.len() == snapshot.workers().len() && pids.is_disjoint(old) {
                return Ok(pids);
            }
            if Instant::now() > until {
                return Err(format!("the pool never settled: {:?}", snapshot.workers()).into());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn stop(self) -> Outcome {
        let _ = self.shutdown.send(());
        self.server.await??;
        self.runtime
            .shutdown(ShutdownRequest::forced(Some("test complete".to_string())))
            .await?;

        Ok(())
    }
}

async fn get(address: std::net::SocketAddr, target: &str) -> Outcome<(u16, String)> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let head = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("the response has no end of headers")?;
    let status = std::str::from_utf8(response.get(9..12).ok_or("no status")?)?.parse()?;

    Ok((
        status,
        String::from_utf8_lossy(&response[split + 4..]).into_owned(),
    ))
}

fn main() -> Outcome {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--worker") => return worker(args.next().as_deref() == Some("1")),
        Some("--threaded-worker") => return threaded_worker(),
        _ => {}
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(prove_forked_workers())
}

fn worker(validate_timestamps: bool) -> Outcome {
    Engine::configure(
        SapiConfig::new()
            .sapi_name("embed")
            .ini_entry("opcache.enable", "1")
            .ini_entry("opcache.revalidate_freq", "0")
            .ini_entry("opcache.file_update_protection", "0")
            .ini_entry(
                "opcache.validate_timestamps",
                if validate_timestamps { "1" } else { "0" },
            ),
    )?;
    PhpWorker::new(|_init: TestInit| {
        Engine::start().expect("engine starts");
        identity()
    })
    .serve()?;

    Ok(())
}

fn threaded_worker() -> Outcome {
    Engine::configure(SapiConfig::new().sapi_name("embed"))?;
    PhpWorker::new(|_init: TestInit| {
        Engine::start().expect("engine starts");
        std::thread::spawn(|| {
            loop {
                std::thread::park();
            }
        });
        identity()
    })
    .serve()?;

    Ok(())
}

fn identity() -> Result<WorkerEngine, WorkerRuntimeIdentityError> {
    Ok(WorkerEngine::new(WorkerRuntimeIdentity::try_new(
        "fixture:forked-workers",
        "fixture",
        Vec::new(),
    )?))
}

async fn prove_forked_workers() -> Outcome {
    let root = tempfile::tempdir()?;
    let public = root.path().join("public");
    std::fs::create_dir_all(public.join("src"))?;
    std::fs::write(public.join("index.php"), "<?php")?;
    std::fs::write(public.join("warm.php"), WARM)?;
    std::fs::write(public.join("hold.php"), HOLD)?;
    std::fs::write(public.join("stress.php"), STRESS)?;
    for class in 0..40 {
        std::fs::write(
            public.join(format!("src/C{class}.php")),
            format!(
                "<?php\nnamespace Stress;\nclass C{class} {{ public function name(): string {{ return 'c{class}'; }} }}\n"
            ),
        )?;
    }

    a_second_worker_finds_the_first_workers_scripts_cached(root.path()).await?;
    a_replacement_worker_compiles_nothing(root.path()).await?;
    exec_workers_are_the_hosts_children_and_forked_ones_are_not(root.path()).await?;
    a_kill_reaches_only_the_worker_it_names(root.path()).await?;
    a_lost_template_takes_its_workers_and_a_new_one_serves_new_code(root.path()).await?;
    workers_killed_while_compiling_leave_the_cache_whole(root.path()).await?;
    a_template_with_a_second_thread_refuses_to_fork(root.path()).await?;

    eprintln!("forked_workers: passed");
    Ok(())
}

fn lib(root: &Path, version: &str) -> Outcome {
    std::fs::write(
        root.join("public/lib.php"),
        format!("<?php return '{version}';"),
    )?;
    Ok(())
}

async fn a_second_worker_finds_the_first_workers_scripts_cached(root: &Path) -> Outcome {
    lib(root, "v1")?;
    let public = root.join("public");
    std::fs::write(public.join("release"), "")?;
    let served = Pool::forked(2).start(root).await?;

    served.get("/hold.php").await?;
    let first = served.json("/warm.php").await?;
    // The pool may hand the hold to either idle worker; only a hold on the
    // first worker sends the second `warm.php` to the other worker.
    let mut attempts = 0;
    let second = loop {
        std::fs::remove_file(public.join("release"))?;
        let _ = std::fs::remove_file(public.join("holding"));
        let hold = served.get("/hold.php");
        let second = async {
            wait_for(|| public.join("holding").exists(), "the hold to start").await?;
            let second = served.json("/warm.php").await?;
            std::fs::write(public.join("release"), "")?;
            Ok::<_, Box<dyn Error>>(second)
        };
        let (held, second) = tokio::join!(hold, second);
        let (held, second) = (held?, second?);
        if held.1.parse::<u64>().ok() == first["pid"].as_u64() {
            break second;
        }
        attempts += 1;
        if attempts == 20 {
            return Err("the hold never ran on the first worker".into());
        }
    };

    assert_ne!(second["pid"], first["pid"], "{second}");
    if caching(&first) {
        assert_eq!(second["misses"], first["misses"], "{first} then {second}");
    }

    served.stop().await
}

async fn a_replacement_worker_compiles_nothing(root: &Path) -> Outcome {
    lib(root, "v1")?;
    let served = Pool {
        max_requests: 1,
        ..Pool::forked(1)
    }
    .start(root)
    .await?;

    let first = served.json("/warm.php").await?;
    let replacement = served.json("/warm.php").await?;

    assert_ne!(replacement["pid"], first["pid"], "{replacement}");
    if caching(&first) {
        assert_eq!(
            replacement["misses"], first["misses"],
            "{first} then {replacement}"
        );
    }

    served.stop().await
}

async fn exec_workers_are_the_hosts_children_and_forked_ones_are_not(root: &Path) -> Outcome {
    lib(root, "v1")?;
    let host = std::process::id();
    let forked = Pool::forked(1).start(root).await?;
    let fork = forked.json("/warm.php").await?;
    let fork_parent = parent(pid(&fork)?)?;
    let template_parent = parent(fork_parent)?;
    forked.stop().await?;

    let executed = Pool {
        process_model: ProcessModel::Exec,
        ..Pool::forked(1)
    }
    .start(root)
    .await?;
    let exec = executed.json("/warm.php").await?;
    let exec_parent = parent(pid(&exec)?)?;
    executed.stop().await?;

    assert_eq!(exec_parent, host, "an executed worker is the host's child");
    assert_ne!(fork_parent, host, "a forked worker is its template's child");
    assert_eq!(template_parent, host, "the template is the host's child");
    // The lifeline is the one descriptor a forked worker holds beyond an
    // executed one's.
    assert_eq!(
        fork["descriptors"].as_u64(),
        exec["descriptors"].as_u64().map(|count| count + 1),
        "forked {fork}, executed {exec}"
    );

    Ok(())
}

async fn a_kill_reaches_only_the_worker_it_names(root: &Path) -> Outcome {
    let public = root.join("public");
    let _ = std::fs::remove_file(public.join("release"));
    let served = Pool {
        request_timeout: Duration::from_secs(1),
        ..Pool::forked(2)
    }
    .start(root)
    .await?;
    let before = served.idle_pids(&BTreeSet::new()).await?;

    let (status, _) = served.get("/hold.php").await?;
    let after = served.idle_pids(&BTreeSet::new()).await?;
    let killed: Vec<u32> = before.difference(&after).copied().collect();
    let kept: Vec<u32> = before.intersection(&after).copied().collect();

    assert_eq!(status, 504);
    assert_eq!(killed.len(), 1, "before {before:?}, after {after:?}");
    assert_eq!(kept.len(), 1, "before {before:?}, after {after:?}");
    wait_for(|| !alive(killed[0]), "the timed-out worker to exit").await?;
    assert!(alive(kept[0]));

    served.stop().await
}

async fn a_lost_template_takes_its_workers_and_a_new_one_serves_new_code(root: &Path) -> Outcome {
    lib(root, "v1")?;
    let served = Pool {
        worker: &["--worker", "0"],
        max_requests: 2,
        ..Pool::forked(1)
    }
    .start(root)
    .await?;

    let first = served.json("/warm.php").await?;
    lib(root, "v2")?;
    let cached = served.json("/warm.php").await?;
    let recycled = served.json("/warm.php").await?;
    let workers = served.idle_pids(&BTreeSet::new()).await?;
    let template = parent(pid(&recycled)?)?;

    let kept = if caching(&first) { "v1" } else { "v2" };

    assert_eq!(first["version"], "v1");
    assert_eq!(cached["version"], kept, "{cached}");
    assert_ne!(recycled["pid"], first["pid"], "{recycled}");
    assert_eq!(
        recycled["version"], kept,
        "a recycled worker forks from the template's cache: {recycled}"
    );

    signal(template, libc::SIGKILL);
    for worker in &workers {
        wait_for(|| !alive(*worker), "a worker of the lost template to exit").await?;
    }
    let replacements = served.idle_pids(&workers).await?;
    let fresh = served.json("/warm.php").await?;
    let new_template = parent(pid(&fresh)?)?;

    assert_eq!(replacements.len(), 1);
    assert!(!alive(template), "the lost template was reaped");
    assert_ne!(new_template, template);
    assert_eq!(fresh["version"], "v2", "{fresh}");

    served.stop().await?;
    wait_for(
        || !alive(new_template),
        "the template to exit with the pool",
    )
    .await
}

async fn workers_killed_while_compiling_leave_the_cache_whole(root: &Path) -> Outcome {
    const DURATION: Duration = Duration::from_secs(3);

    let served = Arc::new(Pool::forked(2).start(root).await?);
    let expected: String = (0..40)
        .map(|class| format!("c{class}"))
        .collect::<Vec<_>>()
        .join(",");
    let stop = Arc::new(AtomicBool::new(false));
    let correct = Arc::new(AtomicUsize::new(0));
    let killed = Arc::new(AtomicUsize::new(0));
    let mut tasks = tokio::task::JoinSet::new();

    for client in 0..4 {
        let (served, stop, correct) =
            (Arc::clone(&served), Arc::clone(&stop), Arc::clone(&correct));
        let expected = format!("{expected} 0");
        tasks.spawn(async move {
            let mut touch = client;
            while !stop.load(Ordering::Relaxed) {
                touch = (touch + 7) % 40;
                let target = if client == 0 {
                    format!("/stress.php?touch={touch}")
                } else {
                    "/stress.php".to_string()
                };
                let Ok((status, body)) = served.get(&target).await else {
                    continue;
                };
                if status == 200 {
                    assert_eq!(body, expected, "a body after a crash");
                    correct.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok::<_, String>(())
        });
    }
    {
        let (served, stop, killed) = (Arc::clone(&served), Arc::clone(&stop), Arc::clone(&killed));
        tasks.spawn(async move {
            let mut round = 0_usize;
            while !stop.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(40)).await;
                let Ok(snapshot) = served.runtime.snapshot() else {
                    continue;
                };
                let busy = snapshot
                    .workers()
                    .iter()
                    .filter(|worker| worker.state == WorkerState::Leased)
                    .find_map(|worker| worker.pid);
                if let Some(pid) = busy {
                    round += 1;
                    // Two segmentation faults among the kills; each costs a
                    // crash report on macOS.
                    let fault = if round.is_multiple_of(20) && round <= 40 {
                        libc::SIGSEGV
                    } else {
                        libc::SIGKILL
                    };
                    signal(pid, fault);
                    killed.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(())
        });
    }

    tokio::time::sleep(DURATION).await;
    stop.store(true, Ordering::Relaxed);
    while let Some(task) = tasks.join_next().await {
        task??;
    }
    served.idle_pids(&BTreeSet::new()).await?;
    let (status, body) = served.get("/stress.php").await?;
    let (correct, killed) = (
        correct.load(Ordering::Relaxed),
        killed.load(Ordering::Relaxed),
    );
    eprintln!("forked_workers: {killed} workers killed mid-request, {correct} correct bodies");

    assert_eq!((status, body), (200, format!("{expected} 0")));
    assert!(killed >= 10, "only {killed} kills");
    assert!(correct >= 100, "only {correct} correct bodies");

    Arc::into_inner(served)
        .ok_or("the pool is still shared")?
        .stop()
        .await
}

async fn a_template_with_a_second_thread_refuses_to_fork(root: &Path) -> Outcome {
    let started = Pool {
        worker: &["--threaded-worker"],
        ..Pool::forked(1)
    }
    .start(root)
    .await;

    match started {
        Err(error) => {
            let message = format!("{error:?}");
            assert!(
                message.contains("runs 2 threads; forking a worker needs exactly one"),
                "{message}"
            );
            Ok(())
        }
        Ok(served) => {
            served.stop().await?;
            Err("a template with two threads forked a worker".into())
        }
    }
}

/// Whether OPcache ran for the request. PHP 8.4's OPcache refuses the `embed`
/// SAPI, so there the scripts compile per request in every process model.
fn caching(response: &Value) -> bool {
    !response["misses"].is_null()
}

fn pid(response: &Value) -> Outcome<u32> {
    Ok(u32::try_from(response["pid"].as_u64().ok_or("no pid")?)?)
}

fn parent(pid: u32) -> Outcome<u32> {
    let output = std::process::Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .output()?;
    Ok(String::from_utf8(output.stdout)?.trim().parse()?)
}

fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 checks that the process exists and sends nothing.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn signal(pid: u32, signal: libc::c_int) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: `pid` names a process this test's pool started.
        unsafe { libc::kill(pid, signal) };
    }
}

async fn wait_for(mut done: impl FnMut() -> bool, what: &str) -> Outcome {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        if Instant::now() > until {
            return Err(format!("timed out waiting for {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    Ok(())
}
