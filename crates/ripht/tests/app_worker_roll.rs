//! Rolling a served application's PHP workers: every worker is replaced while
//! the listener keeps accepting, a busy worker finishes its request first, and
//! the new generation reads PHP's startup files and cache afresh.
//!
//! The binary is its own linked worker. `--run-server <root> <address>` serves
//! through `AppServer::run`, so signals can be sent to it. A worker refuses to
//! start while the file `FAIL_WHILE_ENV` names exists.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ripht::host::{WorkerState, WorkerStatus};
use ripht::tower::Connection;
use ripht::{App, HostControl, ProcessModel, RollError, RollRequest, ShutdownRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type Outcome<T = ()> = Result<T, Box<dyn Error>>;

const LIMIT: Duration = Duration::from_secs(60);
const RUN_SERVER: &str = "--run-server";
const FAIL_WHILE_ENV: &str = "APP_WORKER_ROLL_FAIL_WHILE";

const INDEX: &str = r#"<?php
$root = dirname(__DIR__);
if (isset($_GET['hold'])) {
    touch($root . '/held');
    while (!is_file($root . '/release')) {
        usleep(5000);
        clearstatcache();
    }
}
if (isset($_GET['sleep'])) {
    usleep((int) $_GET['sleep'] * 1000);
}
$status = function_exists('opcache_get_status') ? opcache_get_status(false) : false;
echo implode('|', [
    getmypid(),
    require __DIR__ . '/version.php',
    ini_get('precision'),
    ini_get('memory_limit'),
    $status ? 'cached' : 'uncached',
]);
"#;

fn main() -> Outcome {
    if ripht::advanced::serve::worker::is_worker_process()
        && std::env::var_os(FAIL_WHILE_ENV).is_some_and(|path| Path::new(&path).exists())
    {
        std::process::exit(3);
    }
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).is_some_and(|arg| arg == RUN_SERVER) {
        App::discover(&args[2])?
            .serve(args[3].as_str())
            .workers(2)
            .run()?;
        return Ok(());
    }
    if ripht::worker::dispatch()? {
        return Ok(());
    }

    let project = tempfile::tempdir()?;
    let root = project.path().to_owned();
    write_app(&root)?;
    // SAFETY: no other thread runs yet. Workers inherit this environment.
    unsafe {
        std::env::set_var("PHPRC", root.join("ini"));
        std::env::set_var(FAIL_WHILE_ENV, root.join("refuse"));
    }

    tokio::runtime::Runtime::new()?
        .block_on(async { tokio::time::timeout(LIMIT * 10, verify(&root)).await? })
}

async fn verify(root: &Path) -> Outcome {
    every_worker_is_replaced_while_requests_run(root).await?;
    a_busy_worker_finishes_its_request_before_it_is_replaced(root).await?;
    a_failed_replacement_ends_the_roll_and_the_old_workers_answer(root).await?;
    for model in [
        #[cfg(unix)]
        ProcessModel::Fork,
        ProcessModel::Exec,
    ] {
        cached_code_changes_only_with_a_roll(root, model).await?;
        #[cfg(unix)]
        a_roll_serves_the_release_its_link_names(model).await?;
    }
    a_change_under_a_watched_path_rolls_every_worker(root).await?;
    a_pool_behind_a_caller_owned_server_rolls(root).await?;
    php_startup_files_are_read_again_and_app_ini_is_kept(root).await?;
    #[cfg(unix)]
    sighup_rolls_a_running_server_and_sigterm_still_drains(root).await?;
    eprintln!("app_worker_roll: passed");

    Ok(())
}

fn write_app(root: &Path) -> Outcome {
    fs::create_dir_all(root.join("public"))?;
    fs::create_dir_all(root.join("ini"))?;
    fs::create_dir_all(root.join("watched"))?;
    fs::write(root.join("watched/routes.php"), "<?php // first")?;
    fs::write(root.join("composer.json"), "{}")?;
    fs::write(root.join("public/index.php"), INDEX)?;
    write_version(root, "v1")?;
    write_ini(root, "11", "64M")
}

fn write_version(root: &Path, version: &str) -> Outcome {
    fs::write(
        root.join("public/version.php"),
        format!("<?php return '{version}';"),
    )?;
    Ok(())
}

fn write_ini(root: &Path, precision: &str, memory_limit: &str) -> Outcome {
    fs::write(
        root.join("ini/php.ini"),
        format!("precision = {precision}\nmemory_limit = {memory_limit}\n"),
    )?;
    Ok(())
}

/// What `index.php` reports.
#[derive(Debug)]
struct Reply {
    pid: u32,
    version: String,
    precision: String,
    memory_limit: String,
    cached: bool,
}

async fn body(address: SocketAddr, target: &str) -> Outcome<String> {
    let mut stream = TcpStream::connect(address).await?;
    stream
        .write_all(format!("GET {target} HTTP/1.0\r\nHost: localhost\r\n\r\n").as_bytes())
        .await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("{target}: no end of headers: {response}"))?;
    if !head.starts_with("HTTP/1.0 200") && !head.starts_with("HTTP/1.1 200") {
        return Err(format!("{target}: {response}").into());
    }

    Ok(body.to_owned())
}

async fn get(address: SocketAddr, target: &str) -> Outcome<Reply> {
    let body = body(address, target).await?;
    let fields = body.split('|').collect::<Vec<_>>();
    let [pid, version, precision, memory_limit, cached] = fields[..] else {
        return Err(format!("{target}: {body}").into());
    };

    Ok(Reply {
        pid: pid.parse()?,
        version: version.to_owned(),
        precision: precision.to_owned(),
        memory_limit: memory_limit.to_owned(),
        cached: cached == "cached",
    })
}

fn workers(control: &HostControl) -> Outcome<Vec<WorkerStatus>> {
    Ok(control.snapshot()?.workers().to_vec())
}

fn pids(workers: &[WorkerStatus]) -> BTreeSet<u32> {
    workers.iter().filter_map(|worker| worker.pid).collect()
}

async fn wait_for_workers(
    control: &HostControl,
    what: &str,
    done: impl Fn(&[WorkerStatus]) -> bool,
) -> Outcome<Vec<WorkerStatus>> {
    let until = Instant::now() + LIMIT;
    loop {
        let workers = workers(control)?;
        if done(&workers) {
            return Ok(workers);
        }
        if Instant::now() > until {
            return Err(format!("timed out waiting for {what}: {workers:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_for_file(path: &Path) -> Outcome {
    let until = Instant::now() + LIMIT;
    while !path.is_file() {
        if Instant::now() > until {
            return Err(format!("timed out waiting for {}", path.display()).into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

fn roll(
    control: &HostControl,
    request: RollRequest,
) -> tokio::task::JoinHandle<Result<ripht::RollOutcome, RollError>> {
    let control = control.clone();
    tokio::spawn(async move { control.roll_workers(request).await })
}

/// Every slot runs its next generation on a new process.
fn assert_replaced(before: &[WorkerStatus], after: &[WorkerStatus]) {
    for (old, new) in before.iter().zip(after) {
        assert_eq!(
            new.generation.get(),
            old.generation.get() + 1,
            "{before:?} then {after:?}"
        );
        assert_ne!(new.pid, old.pid, "{before:?} then {after:?}");
    }
}

fn drain() -> ShutdownRequest {
    ShutdownRequest::graceful()
        .drain(Duration::from_secs(5))
        .deadline(Duration::from_secs(10))
        .build()
        .expect("shutdown deadlines")
}

async fn every_worker_is_replaced_while_requests_run(root: &Path) -> Outcome {
    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(4)
        .queue(256)
        .start()
        .await?;
    let address = server.local_address();
    let control = server.control();
    let before = workers(&control)?;
    let sampling = Arc::new(AtomicBool::new(true));
    let most_out_of_service = Arc::new(AtomicUsize::new(0));
    let sampler = {
        let (control, sampling, most) = (
            control.clone(),
            Arc::clone(&sampling),
            Arc::clone(&most_out_of_service),
        );
        tokio::spawn(async move {
            while sampling.load(Ordering::Relaxed) {
                if let Ok(snapshot) = control.snapshot() {
                    let out = snapshot
                        .workers()
                        .iter()
                        .filter(|worker| {
                            matches!(worker.state, WorkerState::Starting | WorkerState::Stopping)
                        })
                        .count();
                    most.fetch_max(out, Ordering::Relaxed);
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    };
    let requests = (0..200)
        .map(|_| tokio::spawn(async move { get(address, "/").await.map_err(|e| e.to_string()) }))
        .collect::<Vec<_>>();

    let outcome = control.roll_workers(RollRequest::default()).await?;
    let mut failed = Vec::new();
    for request in requests {
        if let Err(error) = request.await? {
            failed.push(error);
        }
    }
    sampling.store(false, Ordering::Relaxed);
    sampler.await?;
    let after = workers(&control)?;

    assert!(
        failed.is_empty(),
        "{} requests failed: {failed:?}",
        failed.len()
    );
    assert_eq!(outcome.replaced(), 4);
    assert_replaced(&before, &after);
    assert_eq!(
        most_out_of_service.load(Ordering::Relaxed),
        1,
        "max_unavailable(1) replaces one worker at a time"
    );

    control.request_shutdown(drain()).await?;
    assert!(matches!(
        control.roll_workers(RollRequest::default()).await,
        Err(RollError::NotRunning)
    ));
    server.wait().await?;
    Ok(())
}

async fn a_busy_worker_finishes_its_request_before_it_is_replaced(root: &Path) -> Outcome {
    let (held, release) = (root.join("held"), root.join("release"));
    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(2)
        .start()
        .await?;
    let address = server.local_address();
    let control = server.control();
    let before = workers(&control)?;

    let hold =
        tokio::spawn(async move { get(address, "/?hold=1").await.map_err(|e| e.to_string()) });
    wait_for_file(&held).await?;
    let busy = workers(&control)?
        .into_iter()
        .find(|worker| worker.state == WorkerState::Leased)
        .ok_or("no busy worker")?;
    let first = roll(&control, RollRequest::default());
    let replaced = wait_for_workers(&control, "the idle worker's replacement", |workers| {
        workers.iter().any(|worker| {
            worker.slot_id != busy.slot_id
                && worker.generation.get() == 2
                && worker.state == WorkerState::Idle
        })
    })
    .await?;
    let serving = get(address, "/").await?;

    assert!(
        !pids(&before).contains(&serving.pid) && pids(&replaced).contains(&serving.pid),
        "a new worker serves while the old one is busy: {serving:?}"
    );
    assert!(!first.is_finished(), "the roll waits for the busy worker");
    fs::write(&release, "")?;
    assert_eq!(
        hold.await??.pid,
        busy.pid.ok_or("busy worker has no pid")?,
        "the held request finished on its old worker"
    );
    assert_eq!(first.await??.replaced(), 2);
    fs::remove_file(&held)?;
    fs::remove_file(&release)?;

    let second_before = workers(&control)?;
    let slow = tokio::spawn(async move {
        get(address, "/?sleep=2000")
            .await
            .map_err(|e| e.to_string())
    });
    let slow_worker = wait_for_workers(&control, "the slow request to start", |workers| {
        workers
            .iter()
            .any(|worker| worker.state == WorkerState::Leased)
    })
    .await?
    .into_iter()
    .find(|worker| worker.state == WorkerState::Leased)
    .ok_or("no busy worker")?;
    let second = control.roll_workers(RollRequest::default()).await?;
    let slow = slow.await??;

    assert_eq!(
        Some(slow.pid),
        slow_worker.pid,
        "the slow request kept its worker"
    );
    assert_eq!(second.replaced(), 2);
    assert_replaced(&second_before, &workers(&control)?);

    server.shutdown(ShutdownRequest::forced(None)).await?;
    Ok(())
}

async fn a_failed_replacement_ends_the_roll_and_the_old_workers_answer(root: &Path) -> Outcome {
    let refuse = root.join("refuse");
    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(3)
        .process_model(ProcessModel::Exec)
        .start()
        .await?;
    let address = server.local_address();
    let control = server.control();
    let before = pids(&workers(&control)?);
    fs::write(&refuse, "")?;

    let rolled = control.roll_workers(RollRequest::default()).await;

    let Err(RollError::ReplacementFailed {
        slot: Some(slot), ..
    }) = rolled
    else {
        return Err(format!("{rolled:?}").into());
    };
    for _ in 0..6 {
        let reply = get(address, "/").await?;
        assert!(
            before.contains(&reply.pid),
            "{reply:?} came from an old worker"
        );
    }
    fs::remove_file(&refuse)?;
    let healed = wait_for_workers(&control, "a replacement in the failed slot", |workers| {
        workers[slot as usize].state == WorkerState::Idle
    })
    .await?;
    assert_eq!(
        pids(&healed).intersection(&before).count(),
        2,
        "the other two workers were not replaced"
    );

    server.shutdown(ShutdownRequest::forced(None)).await?;
    Ok(())
}

async fn cached_code_changes_only_with_a_roll(root: &Path, model: ProcessModel) -> Outcome {
    write_version(root, "v1")?;
    // Two workers where they share one OPcache, so an old one is always
    // running while its neighbor is replaced.
    let shares_opcache = cfg!(windows) || model != ProcessModel::Exec;
    let server = App::discover(root)?
        .php_ini("opcache.enable", "1")
        .php_ini("opcache.validate_timestamps", "0")
        .php_ini("opcache.file_update_protection", "0")
        .serve("127.0.0.1:0")
        .workers(if shares_opcache { 2 } else { 1 })
        .process_model(model)
        .start()
        .await?;
    let address = server.local_address();
    let first = get(address, "/").await?;
    write_version(root, "v2")?;
    let before_roll = get(address, "/").await?;

    server
        .control()
        .roll_workers(RollRequest::default())
        .await?;
    let after_roll = get(address, "/").await?;
    eprintln!(
        "app_worker_roll: {model:?} OPcache cached: {}",
        first.cached
    );

    assert_eq!(first.version, "v1");
    if first.cached {
        assert_eq!(before_roll.version, "v1", "{model:?}: OPcache keeps v1");
    }
    assert_ne!(after_roll.pid, first.pid);
    assert_eq!(after_roll.version, "v2", "{model:?}: the roll reads v2");

    server.shutdown(ShutdownRequest::forced(None)).await?;
    write_version(root, "v1")
}

/// An app opened through a link to its release: the document root, the script
/// and the directory PHP runs in all follow the link at the next roll.
#[cfg(unix)]
async fn a_roll_serves_the_release_its_link_names(model: ProcessModel) -> Outcome {
    let project = tempfile::tempdir()?;
    let root = project.path().canonicalize()?;
    let current = root.join("current");
    for release in ["release-a", "release-b"] {
        fs::create_dir_all(root.join(release).join("public"))?;
        fs::write(root.join(release).join("composer.json"), "{}")?;
        fs::write(
            root.join(release).join("public/index.php"),
            "<?php echo implode('|', [$_SERVER['DOCUMENT_ROOT'], __DIR__, getcwd()]);",
        )?;
    }
    std::os::unix::fs::symlink(root.join("release-a"), &current)?;
    let server = App::discover(&current)?
        .serve("127.0.0.1:0")
        .workers(2)
        .process_model(model)
        .start()
        .await?;
    let answer = |release: &str| {
        let (release, public) = (root.join(release), root.join(release).join("public"));
        format!("{0}|{0}|{1}", public.display(), release.display())
    };
    assert_eq!(
        body(server.local_address(), "/").await?,
        answer("release-a")
    );

    let next = root.join("next");
    std::os::unix::fs::symlink(root.join("release-b"), &next)?;
    fs::rename(&next, &current)?;
    fs::remove_dir_all(root.join("release-a"))?;
    server
        .control()
        .roll_workers(RollRequest::default())
        .await?;

    for _ in 0..4 {
        assert_eq!(
            body(server.local_address(), "/").await?,
            answer("release-b")
        );
    }
    server.shutdown(ShutdownRequest::forced(None)).await?;
    Ok(())
}

async fn a_change_under_a_watched_path_rolls_every_worker(root: &Path) -> Outcome {
    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .workers(2)
        .reload_on_change(["watched"])
        .start()
        .await?;
    let control = server.control();
    let before = workers(&control)?;
    // Lets the platform watcher finish registering.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // inotify reports opens and reads; FSEvents reports neither.
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string(root.join("watched/routes.php"))?;
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let unread = workers(&control)?;
        assert_eq!(
            pids(&unread),
            pids(&before),
            "reading a watched file replaced workers"
        );
    }

    let changed = Instant::now();
    fs::write(root.join("watched/routes.php"), "<?php // changed")?;
    let after = wait_for_workers(&control, "every worker to be replaced", |workers| {
        workers.iter().zip(&before).all(|(new, old)| {
            new.state == WorkerState::Idle && new.generation.get() > old.generation.get()
        })
    })
    .await?;
    let elapsed = changed.elapsed();
    eprintln!("app_worker_roll: a watched change replaced every worker in {elapsed:?}");

    assert!(
        pids(&after).is_disjoint(&pids(&before)),
        "{before:?} then {after:?}"
    );
    #[cfg(target_os = "linux")]
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");

    server.shutdown(ShutdownRequest::forced(None)).await?;
    Ok(())
}

async fn a_pool_behind_a_caller_owned_server_rolls(root: &Path) -> Outcome {
    let pool = App::discover(root)?.pool().workers(2).start().await?;
    let control = pool.control();
    let router = axum::Router::new().fallback_service(pool.service());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<Connection>(),
        )
        .await
    });
    let before = control.snapshot()?.workers().to_vec();
    let running = Arc::new(AtomicBool::new(true));
    let client = {
        let running = Arc::clone(&running);
        tokio::spawn(async move {
            let mut served = 0_usize;
            while running.load(Ordering::Relaxed) {
                get(address, "/").await.map_err(|e| e.to_string())?;
                served += 1;
            }
            Ok::<_, String>(served)
        })
    };

    let outcome = control.roll_workers(RollRequest::default()).await?;
    running.store(false, Ordering::Relaxed);
    let served = client.await??;
    let after = control.snapshot()?.workers().to_vec();

    assert_eq!(outcome.replaced(), 2);
    assert!(served > 0);
    assert_replaced(&before, &after);

    server.abort();
    control.shutdown(ShutdownRequest::forced(None)).await?;
    pool.wait().await?;
    Ok(())
}

async fn php_startup_files_are_read_again_and_app_ini_is_kept(root: &Path) -> Outcome {
    write_ini(root, "11", "64M")?;
    let server = App::discover(root)?
        .php_ini("memory_limit", "96M")
        .serve("127.0.0.1:0")
        .workers(1)
        .start()
        .await?;
    let address = server.local_address();
    let before = get(address, "/").await?;
    write_ini(root, "12", "200M")?;

    server
        .control()
        .roll_workers(RollRequest::default())
        .await?;
    let after = get(address, "/").await?;

    assert_eq!(
        (before.precision.as_str(), before.memory_limit.as_str()),
        ("11", "96M")
    );
    assert_eq!(after.precision, "12", "the roll read PHPRC's php.ini again");
    assert_eq!(
        after.memory_limit, "96M",
        "App::php_ini stays as the server started"
    );

    server.shutdown(ShutdownRequest::forced(None)).await?;
    write_ini(root, "11", "64M")
}

/// `AppServer::run` in a child process, killed if the test ends first.
#[cfg(unix)]
struct RunServer(Child);

#[cfg(unix)]
impl Drop for RunServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
impl RunServer {
    fn signal(&self, signal: libc::c_int) {
        let pid = libc::pid_t::try_from(self.0.id()).expect("pid fits");
        // SAFETY: `pid` names the child this test started and has not reaped.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }
}

#[cfg(unix)]
async fn sighup_rolls_a_running_server_and_sigterm_still_drains(root: &Path) -> Outcome {
    let (held, release) = (root.join("held"), root.join("release"));
    let address = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let mut server = RunServer(
        Command::new(std::env::current_exe()?)
            .args([
                RUN_SERVER.as_ref(),
                root.as_os_str(),
                address.to_string().as_ref(),
            ])
            .stdout(Stdio::null())
            .spawn()?,
    );
    let until = Instant::now() + LIMIT;
    while get(address, "/").await.is_err() {
        if Instant::now() > until {
            return Err("AppServer::run never answered".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut old = BTreeSet::new();
    for _ in 0..10 {
        old.insert(get(address, "/").await?.pid);
    }

    server.signal(libc::SIGHUP);
    let mut fresh = 0;
    while fresh < 10 {
        if Instant::now() > until {
            return Err(format!("SIGHUP replaced no worker; old {old:?}").into());
        }
        let reply = get(address, "/").await?;
        fresh = if old.contains(&reply.pid) {
            0
        } else {
            fresh + 1
        };
    }

    let hold =
        tokio::spawn(async move { get(address, "/?hold=1").await.map_err(|e| e.to_string()) });
    wait_for_file(&held).await?;
    server.signal(libc::SIGHUP);
    tokio::time::sleep(Duration::from_millis(300)).await;
    server.signal(libc::SIGTERM);
    tokio::time::sleep(Duration::from_millis(300)).await;
    fs::write(&release, "")?;
    hold.await??;
    let status = tokio::task::spawn_blocking(move || server.0.wait()).await??;

    assert!(
        status.success(),
        "AppServer::run drained and exited: {status}"
    );
    fs::remove_file(&held)?;
    fs::remove_file(&release)?;
    Ok(())
}
