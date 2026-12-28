use std::collections::BTreeSet;
use std::error::Error;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ripht_host::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpRequestPayload, PhpResponseEvent, PoolConfig,
    ProcessModel, ResolverConfig, RestartPolicy, RollError, RollRequest, RuntimeAdapter,
    RuntimeError, ServeResolver, ShutdownRequest, WorkerCommand, WorkerCount, WorkerMemoryPolicy,
    WorkerState, WorkerStatus, host_router, project_request, serve_router,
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

const FAIL_WHILE_ENV: &str = "FORKED_WORKERS_FAIL_WHILE";
const SLOW_WHILE_ENV: &str = "FORKED_WORKERS_SLOW_WHILE";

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

const LARGE: &str = r#"<?php
ini_set('memory_limit', '-1');
$held = str_repeat('x', 200 << 20);
usleep(500_000);
echo 'done';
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
    startup_timeout: Duration,
    process_model: ProcessModel,
    worker: &'static [&'static str],
    /// The last slot runs a command of its own, so the pool forks from two
    /// templates.
    two_templates: bool,
    /// The last slot's command refuses to start while this file exists.
    fail_while: Option<PathBuf>,
    /// The last slot's command waits to start while this file exists.
    slow_while: Option<PathBuf>,
    memory: Option<WorkerMemoryPolicy>,
}

impl Pool {
    fn forked(workers: u32) -> Self {
        Self {
            workers,
            max_requests: 1_000,
            request_timeout: Duration::from_secs(10),
            startup_timeout: Duration::from_secs(10),
            process_model: ProcessModel::Fork,
            worker: &["--worker", "1"],
            two_templates: false,
            fail_while: None,
            slow_while: None,
            memory: None,
        }
    }

    async fn start(self, root: &Path) -> Outcome<Served> {
        let command = WorkerCommand::new(std::env::current_exe()?)?.arg(self.worker[0]);
        let command = self.worker[1..]
            .iter()
            .fold(command, |command, arg| command.arg(arg));
        let last = if self.two_templates {
            command.clone().arg("--second-template")
        } else {
            command.clone()
        };
        let last = match &self.fail_while {
            Some(path) => last.env(FAIL_WHILE_ENV, path),
            None => last,
        };
        let last = match &self.slow_while {
            Some(path) => last.env(SLOW_WHILE_ENV, path),
            None => last,
        };
        let first = if self.two_templates {
            command
        } else {
            last.clone()
        };
        let config = PoolConfig::builder(WorkerCount::Fixed(
            NonZeroU32::new(self.workers).ok_or("no workers")?,
        ))
        .max_requests(NonZeroU32::new(self.max_requests).ok_or("max_requests is zero")?)
        .request_timeout(self.request_timeout)
        .startup_timeout(self.startup_timeout)
        .shutdown_grace(Duration::from_millis(50))
        .restart(RestartPolicy::OnCrash)
        .process_model(self.process_model);
        let config = match self.memory {
            Some(policy) => config.worker_memory(policy),
            None => config,
        }
        .build()?;
        let resolver = ServeResolver::new(root, &ResolverConfig::default())?;
        let mut commands = vec![first; self.workers as usize - 1];
        commands.push(last);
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

pub(super) fn main() -> Outcome {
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
        if std::env::var_os(FAIL_WHILE_ENV).is_some_and(|path| Path::new(&path).exists()) {
            return Err(std::io::Error::other("refused while the marker exists"));
        }
        if let Some(path) = std::env::var_os(SLOW_WHILE_ENV).map(PathBuf::from)
            && path.exists()
        {
            // Renamed into place so the test never reads a half-written pid.
            let partial = path.with_extension("pid.tmp");
            std::fs::write(&partial, std::process::id().to_string())?;
            std::fs::rename(&partial, path.with_extension("pid"))?;
            while path.exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Engine::start().expect("engine starts");
        identity().map_err(std::io::Error::other)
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
    std::fs::write(public.join("crash.php"), "<?php posix_kill(getmypid(), 9);")?;
    std::fs::write(public.join("large.php"), LARGE)?;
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
    a_pool_whose_template_fails_answers_again_once_one_starts(root.path()).await?;
    for process_model in [ProcessModel::Fork, ProcessModel::Exec] {
        a_page_that_crashes_php_takes_down_no_other_request(root.path(), process_model).await?;
        a_page_over_the_memory_limit_costs_only_its_worker(root.path(), process_model).await?;
    }
    a_kill_reaches_only_the_worker_it_names(root.path()).await?;
    a_lost_template_takes_its_workers_and_a_new_one_serves_new_code(root.path()).await?;
    a_template_that_hangs_holds_up_neither_an_answer_nor_a_shutdown(root.path()).await?;
    for limit in [Duration::from_secs(10), Duration::from_millis(1500)] {
        a_start_that_a_hung_template_leaves_unanswered_gets_a_new_one(root.path(), limit).await?;
    }
    workers_killed_while_compiling_leave_the_cache_whole(root.path()).await?;
    a_template_with_a_second_thread_refuses_to_fork(root.path()).await?;
    a_roll_forks_every_worker_from_a_new_template_and_the_old_one_exits(root.path()).await?;
    a_template_that_fails_to_start_fails_the_roll_before_any_worker_stops(root.path()).await?;
    no_template_is_published_when_the_second_fails_to_start(root.path()).await?;
    a_second_template_lost_mid_roll_ends_the_roll(root.path()).await?;
    a_template_still_starting_at_shutdown_is_stopped_unpublished(root.path()).await?;
    a_shutdown_cancels_the_start_of_a_replacement_template(root.path()).await?;
    an_older_preparation_never_publishes_after_a_newer_roll_fails(root.path()).await?;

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
    if is_caching(&first) {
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
    if is_caching(&first) {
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

async fn a_pool_whose_template_fails_answers_again_once_one_starts(root: &Path) -> Outcome {
    let refuse = root.join("refuse");
    let served = Pool {
        fail_while: Some(refuse.clone()),
        ..Pool::forked(2)
    }
    .start(root)
    .await?;
    let before = served.idle_pids(&BTreeSet::new()).await?;
    let template = parent(*before.first().ok_or("no worker")?)?;

    std::fs::write(&refuse, "")?;
    signal(template, libc::SIGKILL);
    served
        .wait_for_workers("two failed starts in each slot", |workers| {
            workers.iter().all(|worker| worker.generation.get() >= 4)
        })
        .await?;
    assert_eq!(served.get("/index.php").await?.0, 503);

    std::fs::remove_file(&refuse)?;
    served.idle_pids(&before).await?;
    assert_eq!(served.get("/index.php").await?.0, 200);

    served.stop().await
}

async fn a_page_that_crashes_php_takes_down_no_other_request(
    root: &Path,
    process_model: ProcessModel,
) -> Outcome {
    lib(root, "v1")?;
    let served = Pool {
        process_model,
        ..Pool::forked(1)
    }
    .start(root)
    .await?;

    for crash in 1..=10 {
        let (status, _) = served.get("/crash.php").await?;
        assert_eq!(status, 502, "crash {crash} in a row");
    }
    for crash in 1..=10 {
        let (status, _) = served.get("/crash.php").await?;
        assert_eq!(status, 502, "crash {crash} between good pages");
        served.json("/warm.php").await?;
    }

    let generation = served.runtime.snapshot()?.workers()[0].generation.get();
    assert_eq!(generation, 21, "one start for each crash");

    served.stop().await
}

/// The page stays over the limit for longer than two samples are apart, so
/// every request costs its worker.
async fn a_page_over_the_memory_limit_costs_only_its_worker(
    root: &Path,
    process_model: ProcessModel,
) -> Outcome {
    let served = Pool {
        process_model,
        memory: Some(WorkerMemoryPolicy::new(
            NonZeroU64::new(160 << 20).ok_or("memory limit")?,
            Duration::from_millis(200),
        )?),
        ..Pool::forked(1)
    }
    .start(root)
    .await?;

    for request in 1..=5 {
        let (status, body) = served.get("/large.php").await?;
        assert_eq!((status, body.as_str()), (200, "done"), "request {request}");
    }

    let workers = served
        .wait_for_workers("the last replacement", |workers| {
            workers[0].state == WorkerState::Idle
        })
        .await?;
    assert_eq!(
        workers[0].generation.get(),
        6,
        "one replacement for each request"
    );

    served.stop().await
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
    wait_for(|| !is_alive(killed[0]), "the timed-out worker to exit").await?;
    assert!(is_alive(kept[0]));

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

    let kept = if is_caching(&first) { "v1" } else { "v2" };

    assert_eq!(first["version"], "v1");
    assert_eq!(cached["version"], kept, "{cached}");
    assert_ne!(recycled["pid"], first["pid"], "{recycled}");
    assert_eq!(
        recycled["version"], kept,
        "a recycled worker forks from the template's cache: {recycled}"
    );

    signal(template, libc::SIGKILL);
    for worker in &workers {
        wait_for(
            || !is_alive(*worker),
            "a worker of the lost template to exit",
        )
        .await?;
    }
    let replacements = served.idle_pids(&workers).await?;
    let fresh = served.json("/warm.php").await?;
    let new_template = parent(pid(&fresh)?)?;

    assert_eq!(replacements.len(), 1);
    assert!(!is_alive(template), "the lost template was reaped");
    assert_ne!(new_template, template);
    assert_eq!(fresh["version"], "v2", "{fresh}");

    served.stop().await?;
    wait_for(
        || !is_alive(new_template),
        "the template to exit with the pool",
    )
    .await
}

/// A process that got SIGSTOP answers nothing until SIGCONT or SIGKILL.
async fn a_template_that_hangs_holds_up_neither_an_answer_nor_a_shutdown(root: &Path) -> Outcome {
    let limit = Duration::from_secs(5);
    let served = Pool::forked(2).start(root).await?;
    let unused = served.idle_pids(&BTreeSet::new()).await?;
    let worker = *unused.first().ok_or("no worker")?;
    signal(parent(worker)?, libc::SIGSTOP);
    signal(worker, libc::SIGKILL);
    let before = served.idle_pids(&unused).await?;

    let template = parent(*before.first().ok_or("no worker")?)?;
    signal(template, libc::SIGSTOP);
    let (status, _) = tokio::time::timeout(limit, served.get("/crash.php"))
        .await
        .map_err(|_| "the crashed page got no answer")??;
    assert_eq!(status, 502);
    wait_for(|| !is_alive(template), "the hung template to end").await?;
    let after = served.idle_pids(&before).await?;
    assert_eq!(served.get("/index.php").await?.0, 200);

    let template = parent(*after.first().ok_or("no worker")?)?;
    signal(template, libc::SIGSTOP);
    tokio::time::timeout(limit, served.stop())
        .await
        .map_err(|_| "the shutdown waited for the hung template")??;
    wait_for(|| !is_alive(template), "the hung template to end").await
}

async fn a_start_that_a_hung_template_leaves_unanswered_gets_a_new_one(
    root: &Path,
    startup_timeout: Duration,
) -> Outcome {
    let served = Pool {
        startup_timeout,
        ..Pool::forked(1)
    }
    .start(root)
    .await?;
    let mut worker = served.idle_pids(&BTreeSet::new()).await?;
    let template = parent(*worker.first().ok_or("no worker")?)?;
    // Each unused worker that ends doubles the pause before the next start.
    for _ in 0..3 {
        signal(*worker.first().ok_or("no worker")?, libc::SIGKILL);
        worker = served.idle_pids(&worker).await?;
    }
    signal(*worker.first().ok_or("no worker")?, libc::SIGKILL);
    served
        .wait_for_workers("the pause before a start", |workers| {
            workers[0].state == WorkerState::Retrying
        })
        .await?;

    signal(template, libc::SIGSTOP);

    let replacement = served.idle_pids(&worker).await?;
    assert_ne!(parent(*replacement.first().ok_or("no worker")?)?, template);
    assert_eq!(served.get("/index.php").await?.0, 200);
    served.stop().await
}

async fn workers_killed_while_compiling_leave_the_cache_whole(root: &Path) -> Outcome {
    const KILLS: usize = 60;
    const CORRECT_BODIES: usize = 100;

    let served = Arc::new(Pool::forked(2).start(root).await?);
    let expected: String = (0..40)
        .map(|class| format!("c{class}"))
        .collect::<Vec<_>>()
        .join(",");
    let stop = Arc::new(AtomicBool::new(false));
    let correct = Arc::new(AtomicUsize::new(0));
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
    let mut killed = 0_usize;
    while killed < KILLS {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let busy = served
            .workers()?
            .into_iter()
            .find(|worker| worker.state == WorkerState::Leased)
            .and_then(|worker| worker.pid);
        if let Some(pid) = busy {
            killed += 1;
            // Two segmentation faults among the kills; each costs a crash
            // report on macOS.
            let fault = if matches!(killed, 20 | 40) {
                libc::SIGSEGV
            } else {
                libc::SIGKILL
            };
            signal(pid, fault);
        }
    }
    wait_for(
        || correct.load(Ordering::Relaxed) >= CORRECT_BODIES,
        "correct bodies between the crashes",
    )
    .await?;
    stop.store(true, Ordering::Relaxed);
    while let Some(task) = tasks.join_next().await {
        task??;
    }
    served.idle_pids(&BTreeSet::new()).await?;
    let (status, body) = served.get("/stress.php").await?;
    let correct = correct.load(Ordering::Relaxed);
    eprintln!("forked_workers: {killed} workers killed mid-request, {correct} correct bodies");

    assert_eq!((status, body), (200, format!("{expected} 0")));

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

impl Served {
    fn workers(&self) -> Outcome<Vec<WorkerStatus>> {
        Ok(self.runtime.snapshot()?.workers().to_vec())
    }

    async fn wait_for_workers(
        &self,
        what: &str,
        done: impl Fn(&[WorkerStatus]) -> bool,
    ) -> Outcome<Vec<WorkerStatus>> {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let workers = self.workers()?;
            if done(&workers) {
                return Ok(workers);
            }
            if Instant::now() > until {
                return Err(format!("timed out waiting for {what}: {workers:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn roll(&self) -> tokio::task::JoinHandle<Result<ripht_host::RollOutcome, RollError>> {
        let control = self.runtime.control();
        tokio::spawn(async move { control.roll_workers(RollRequest::default()).await })
    }
}

/// Runs `during` while one worker holds `hold.php`, then releases it.
async fn while_holding<T>(
    served: &Served,
    root: &Path,
    during: impl std::future::Future<Output = Outcome<T>>,
) -> Outcome<(u32, T)> {
    let public = root.join("public");
    let _ = std::fs::remove_file(public.join("release"));
    let _ = std::fs::remove_file(public.join("holding"));
    let hold = served.get("/hold.php");
    let during = async {
        wait_for(|| public.join("holding").exists(), "the hold to start").await?;
        let result = during.await;
        std::fs::write(public.join("release"), "")?;
        result
    };
    let (held, during) = tokio::join!(hold, during);
    let (status, pid) = held?;
    assert_eq!(status, 200, "{pid}");

    Ok((pid.parse()?, during?))
}

fn pids(workers: &[WorkerStatus]) -> BTreeSet<u32> {
    workers.iter().filter_map(|worker| worker.pid).collect()
}

async fn a_roll_forks_every_worker_from_a_new_template_and_the_old_one_exits(
    root: &Path,
) -> Outcome {
    let served = Pool::forked(2).start(root).await?;
    let before = served.idle_pids(&BTreeSet::new()).await?;
    let old_template = parent(*before.first().ok_or("no worker")?)?;
    let roll = served.roll();

    let (held, new_template) = while_holding(&served, root, async {
        let workers = served
            .wait_for_workers("the idle worker's replacement", |workers| {
                workers.iter().any(|worker| {
                    worker.state == WorkerState::Idle
                        && worker.pid.is_some_and(|pid| !before.contains(&pid))
                })
            })
            .await?;
        let replacement = pids(&workers)
            .difference(&before)
            .copied()
            .next()
            .ok_or("no replacement")?;
        let new_template = parent(replacement)?;

        assert_ne!(new_template, old_template);
        assert!(is_alive(old_template), "the busy worker keeps its template");
        assert!(!roll.is_finished(), "the roll waits for the busy worker");
        Ok(new_template)
    })
    .await?;
    let outcome = roll.await??;
    let after = served.idle_pids(&before).await?;

    assert!(
        before.contains(&held),
        "the held request ran on an old worker"
    );
    assert_eq!(outcome.replaced(), 2);
    for pid in &after {
        assert_eq!(
            parent(*pid)?,
            new_template,
            "{pid} forked from the new template"
        );
    }
    wait_for(|| !is_alive(old_template), "the old template to exit").await?;

    served.stop().await?;
    wait_for(
        || !is_alive(new_template),
        "the new template to exit with the pool",
    )
    .await
}

async fn a_template_that_fails_to_start_fails_the_roll_before_any_worker_stops(
    root: &Path,
) -> Outcome {
    let refuse = root.join("refuse");
    let served = Pool {
        fail_while: Some(refuse.clone()),
        ..Pool::forked(2)
    }
    .start(root)
    .await?;
    let before = served.workers()?;
    let template = parent(*pids(&before).first().ok_or("no worker")?)?;
    std::fs::write(&refuse, "")?;

    let refused = served.roll().await?;

    assert!(
        matches!(
            &refused,
            Err(RollError::ReplacementFailed {
                slot: None,
                source: RuntimeError::WorkerStartupFailed(message),
            }) if message.contains("refused while the marker exists")
        ),
        "{refused:?}"
    );
    assert_eq!(served.workers()?, before, "no worker stopped");
    assert_eq!(
        served.get("/index.php").await?.0,
        200,
        "the old workers serve"
    );
    assert_eq!(
        parent(*pids(&served.workers()?).first().ok_or("no worker")?)?,
        template
    );

    std::fs::remove_file(&refuse)?;
    assert_eq!(
        served.roll().await??.replaced(),
        2,
        "a roll after the fix succeeds"
    );

    served.stop().await
}

async fn no_template_is_published_when_the_second_fails_to_start(root: &Path) -> Outcome {
    let refuse = root.join("refuse");
    let served = Pool {
        two_templates: true,
        fail_while: Some(refuse.clone()),
        ..Pool::forked(2)
    }
    .start(root)
    .await?;
    let before = served.idle_pids(&BTreeSet::new()).await?;
    let workers = served.workers()?;
    let first = workers[0].pid.ok_or("slot 0 has no worker")?;
    let templates = (
        parent(first)?,
        parent(workers[1].pid.ok_or("slot 1 has no worker")?)?,
    );
    assert_ne!(
        templates.0, templates.1,
        "two commands fork from two templates"
    );
    std::fs::write(&refuse, "")?;

    let refused = served.roll().await?;

    assert!(
        matches!(
            refused,
            Err(RollError::ReplacementFailed { slot: None, .. })
        ),
        "{refused:?}"
    );
    assert_eq!(pids(&served.workers()?), before, "no worker stopped");
    signal(first, libc::SIGKILL);
    let workers = served
        .wait_for_workers("slot 0's replacement", |workers| {
            workers[0].state == WorkerState::Idle && workers[0].pid.is_some_and(|pid| pid != first)
        })
        .await?;
    assert_eq!(
        parent(workers[0].pid.ok_or("slot 0 has no worker")?)?,
        templates.0,
        "the first command's new template was never published"
    );

    std::fs::remove_file(&refuse)?;
    served.stop().await
}

async fn a_second_template_lost_mid_roll_ends_the_roll(root: &Path) -> Outcome {
    let served = Pool::forked(2).start(root).await?;
    let before = served.idle_pids(&BTreeSet::new()).await?;
    let roll = served.roll();

    let (_, ended) = while_holding(&served, root, async {
        let mut seen = before.clone();
        for loss in 1..=2 {
            let workers = served
                .wait_for_workers("a worker from a new template", |workers| {
                    workers.iter().any(|worker| {
                        worker.state == WorkerState::Idle
                            && worker.pid.is_some_and(|pid| !seen.contains(&pid))
                    })
                })
                .await?;
            let fresh = pids(&workers)
                .difference(&seen)
                .copied()
                .next()
                .ok_or("no new worker")?;
            seen.insert(fresh);
            let template = parent(fresh)?;
            signal(template, libc::SIGKILL);
            wait_for(|| !is_alive(template), "the killed template to be reaped").await?;
            if loss == 1 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(
                    !roll.is_finished(),
                    "one lost template leaves the roll running"
                );
            }
        }
        Ok(tokio::time::timeout(Duration::from_secs(10), roll).await??)
    })
    .await?;

    assert!(
        matches!(
            ended,
            Err(RollError::ReplacementFailed {
                slot: None,
                source: RuntimeError::WorkerTemplateLost,
            })
        ),
        "{ended:?}"
    );
    served.stop().await
}

/// Waits for the template held by `slow` to report its pid.
async fn starting_template(slow: &Path) -> Outcome<u32> {
    let pid = slow.with_extension("pid");
    wait_for(|| pid.exists(), "the new template to start").await?;
    let template = std::fs::read_to_string(&pid)?.parse()?;
    std::fs::remove_file(&pid)?;

    Ok(template)
}

async fn a_template_still_starting_at_shutdown_is_stopped_unpublished(root: &Path) -> Outcome {
    let slow = root.join("slow");
    let served = Pool {
        slow_while: Some(slow.clone()),
        ..Pool::forked(2)
    }
    .start(root)
    .await?;
    std::fs::write(&slow, "")?;
    let roll = served.roll();
    let starting = starting_template(&slow).await?;

    served
        .runtime
        .control()
        .request_shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await?;
    let ended = roll.await?;

    assert!(matches!(ended, Err(RollError::NotRunning)), "{ended:?}");
    wait_for(
        || !is_alive(starting),
        "the starting template to be stopped",
    )
    .await?;
    std::fs::remove_file(&slow)?;
    served.stop().await
}

async fn a_shutdown_cancels_the_start_of_a_replacement_template(root: &Path) -> Outcome {
    let slow = root.join("slow");
    let served = Pool {
        slow_while: Some(slow.clone()),
        ..Pool::forked(2)
    }
    .start(root)
    .await?;
    let template = parent(
        *served
            .idle_pids(&BTreeSet::new())
            .await?
            .first()
            .ok_or("no worker")?,
    )?;
    std::fs::write(&slow, "")?;
    signal(template, libc::SIGKILL);
    let starting = starting_template(&slow).await?;

    tokio::time::timeout(Duration::from_secs(5), served.stop())
        .await
        .map_err(|_| "the shutdown waited for the starting template")??;

    wait_for(
        || !is_alive(starting),
        "the starting template to be stopped",
    )
    .await?;
    std::fs::remove_file(&slow)?;
    Ok(())
}

async fn an_older_preparation_never_publishes_after_a_newer_roll_fails(root: &Path) -> Outcome {
    let (slow, refuse) = (root.join("slow"), root.join("refuse"));
    let served = Pool {
        slow_while: Some(slow.clone()),
        fail_while: Some(refuse.clone()),
        ..Pool::forked(2)
    }
    .start(root)
    .await?;
    let before = served.workers()?;
    let template = parent(*pids(&before).first().ok_or("no worker")?)?;
    std::fs::write(&slow, "")?;
    let older = served.roll();
    let starting = starting_template(&slow).await?;

    std::fs::write(&refuse, "")?;
    let newer = served.roll().await?;
    std::fs::remove_file(&refuse)?;
    std::fs::remove_file(&slow)?;
    let older = older.await?;

    assert!(
        matches!(newer, Err(RollError::ReplacementFailed { slot: None, .. })),
        "{newer:?}"
    );
    assert!(
        matches!(older, Err(RollError::ReplacementFailed { slot: None, .. })),
        "{older:?}"
    );
    wait_for(
        || !is_alive(starting),
        "the older preparation's template to end",
    )
    .await?;
    assert_eq!(served.workers()?, before, "no worker stopped");
    let first = before[0].pid.ok_or("slot 0 has no worker")?;
    signal(first, libc::SIGKILL);
    let workers = served
        .wait_for_workers("slot 0's replacement", |workers| {
            workers[0].state == WorkerState::Idle && workers[0].pid.is_some_and(|pid| pid != first)
        })
        .await?;
    assert_eq!(
        parent(workers[0].pid.ok_or("slot 0 has no worker")?)?,
        template,
        "the old template still serves"
    );

    served.stop().await
}

/// Whether OPcache ran for the request. PHP 8.4's OPcache refuses the `embed`
/// SAPI, so there the scripts compile per request in every process model.
fn is_caching(response: &Value) -> bool {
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

fn is_alive(pid: u32) -> bool {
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
