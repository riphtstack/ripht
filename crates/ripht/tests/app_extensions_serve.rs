//! `App::extensions` on a served app: Rust routes beside PHP and, with
//! `native`, offload jobs, duplex endpoints and extension natives in
//! the linked workers.
//!
//! Each scenario runs in a child process of this binary, because `App::serve`
//! workers re-execute the program that started them.

use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use ripht::advanced::extension::{Router, routing};
use ripht::advanced::serve::MountPrefix;
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName, ExtensionRegistry,
    ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use ripht::host::{HostFact, WorkerStatus};
use ripht::{App, ServeErrorKind};

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);
/// Only a hang takes this long.
const LIMIT: Duration = Duration::from_secs(20);

const CHILD_FLAG: &str = "--app-extensions-child";

/// The serving child's pid, inherited by its workers, so a builder can tell
/// a worker from the parent after the worker markers are cleared.
const PARENT_PID_ENV: &str = "RIPHT_TEST_PARENT_PID";

fn in_worker() -> bool {
    std::env::var(PARENT_PID_ENV).is_ok_and(|parent| parent != std::process::id().to_string())
}

fn name(text: &str) -> ExtensionName {
    ExtensionName::new(text).expect("a valid extension name")
}

/// Mounts `/healthz`, served by Rust.
struct Health;

impl Extension for Health {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(name("health"), ONE).declares(Capability::Host)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.host()?.mount(
            MountPrefix::new("/healthz")?,
            Router::new().route("/", routing::get(|| async { "ok from rust" })),
        )
    }
}

/// Refuses to register.
struct Broken;

impl Extension for Broken {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(name("broken"), ONE).declares(Capability::Host)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.host()?.mount(
            MountPrefix::new("/healthz")?,
            Router::new().route("/", routing::get(|| async { "first" })),
        )?;
        registry.host()?.mount(
            MountPrefix::new("/healthz")?,
            Router::new().route("/", routing::get(|| async { "second" })),
        )
    }
}

#[cfg(feature = "native")]
mod worker_extensions {
    use std::ffi::c_void;
    use std::io::{Read, Write};

    use ripht::PhpValue;
    use ripht::advanced::execution::native::{self, ArgInfo, Function, NativeType, ReturnValue};
    use ripht::advanced::extension::DuplexSocket;
    use ripht::extension::{
        Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionRegistry,
    };

    use super::{ONE, name};

    fn upper(input: &[u8]) -> Result<Vec<u8>, String> {
        Ok(input.to_ascii_uppercase())
    }

    /// Registers the offload job `upper`.
    pub struct Jobs;

    impl Extension for Jobs {
        fn descriptor(&self) -> ExtensionDescriptor {
            ExtensionDescriptor::new(name("jobs"), ONE).declares(Capability::Offload)
        }

        fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
            registry.offload()?.register("upper", upper)
        }
    }

    fn echo(socket: DuplexSocket) {
        let Ok(mut stream) = socket.into_std() else {
            return;
        };
        let mut received = Vec::new();
        if stream.read_to_end(&mut received).is_ok() {
            let mut reply = b"echo:".to_vec();
            reply.extend(received);
            let _ = stream.write_all(&reply);
        }
    }

    /// Registers the duplex endpoint `echo`, which responds with `echo:` plus what it
    /// read once PHP shuts its write side.
    pub struct Echo;

    impl Extension for Echo {
        fn descriptor(&self) -> ExtensionDescriptor {
            ExtensionDescriptor::new(name("echo"), ONE).declares(Capability::Duplex)
        }

        fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
            registry.duplex()?.register("echo", echo)
        }
    }

    unsafe extern "C" fn zif_slugify(execute_data: *mut c_void, return_value: *mut ReturnValue) {
        // SAFETY: PHP supplies both pointers for this active native invocation;
        // `invoke` validates them and contains Rust panics.
        let _ = unsafe {
            native::invoke(execute_data, return_value, |_call| {
                Ok(PhpValue::string(b"from-extension".to_vec()))
            })
        };
    }

    static ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::String, 0)];

    static COLLIDING: [Function; 1] = [
        // SAFETY: the name and arginfo point to immutable static data, and the
        // handler uses PHP's native function calling convention.
        unsafe {
            Function::new_unchecked(
                c"ACME\\TEXT\\SLUGIFY".as_ptr(),
                zif_slugify,
                ARGINFO.as_ptr().cast(),
                0,
            )
        },
    ];

    /// Registers a native named `ACME\TEXT\SLUGIFY`, the app's typed function
    /// name in upper case.
    pub struct Colliding;

    impl Extension for Colliding {
        fn descriptor(&self) -> ExtensionDescriptor {
            ExtensionDescriptor::new(name("colliding"), ONE).declares(Capability::PhpNative)
        }

        fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
            registry.php()?.register_functions(&COLLIDING)
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(feature = "native")]
    if std::env::var_os("RIPHT_CHILD_PROCESS").is_some() {
        return child("floor", "");
    }
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).is_some_and(|arg| arg == CHILD_FLAG) {
        return child(&args[2], &args[3]);
    }

    let project = tempfile::tempdir()?;
    let root = project.path().join("app");
    write_app(&root)?;

    in_process_refusals(&root)?;

    let address = unused_address()?;
    let mut server = spawn(project.path(), "routes", &address)?;
    assert_eq!(get(&address, "/healthz", &mut server.0)?, "ok from rust");
    assert_eq!(get(&address, "/", &mut server.0)?, "php-root");
    server.stop()?;

    let released = unused_address()?;
    let failed = output(project.path(), "parent-build-error", &released)?;
    assert_released("parent-build-error", &released)?;
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success());
    assert!(stderr.contains("kind=Extensions"), "{stderr}");
    assert!(
        stderr.contains("building the application's extensions"),
        "{stderr}"
    );

    let released = unused_address()?;
    let failed = output(project.path(), "worker-build-error", &released)?;
    assert_released("worker-build-error", &released)?;
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success(), "{stderr}");
    assert!(stderr.contains("kind=WorkerNotReady"), "{stderr}");
    assert!(stderr.contains("cannot register"), "{stderr}");

    let retried = output(project.path(), "retry", &unused_address()?)?;
    let stdout = String::from_utf8_lossy(&retried.stdout);
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert!(stdout.contains("occupied refused: kind=Host"), "{stdout}");
    let in_use = if cfg!(windows) {
        "os error 10048"
    } else {
        "Address already in use"
    };
    assert!(stdout.contains(in_use), "{stdout}");
    assert!(stdout.contains("retry served: ok from rust"), "{stdout}");

    // The worker scenarios start PHP children and probe them by pid.
    #[cfg(all(feature = "native", unix))]
    worker_scenarios(project.path())?;

    Ok(())
}

#[cfg(all(feature = "native", unix))]
fn worker_scenarios(project: &Path) -> Result<(), Box<dyn Error>> {
    let root = project.join("app");
    let address = unused_address()?;
    fs::write(
        root.join("autoload.php"),
        r#"<?php
final class Task
{
    public static function other(): int { return 0; }

    public static function run(): int
    {
        $fd = (int) getenv('RIPHT_CHILD_HANDLE');
        if (defined('RECORD_PID')) {
            file_put_contents(__DIR__.'/entered', getmypid());
        }
        if (PHP_OS_FAMILY === 'Linux') {
            preg_match('/^SigBlk:\s+(\w+)/m', file_get_contents('/proc/self/status'), $mask);
            if (hexdec($mask[1]) & (1 << 14)) {
                ripht_fd_write($fd, 'SIGTERM blocked');
                return 1;
            }
        }
        if (getenv('RIPHT_REQUEST_LOCAL') !== 'baseline') {
            ripht_fd_write($fd, 'wrong environment');
            return 1;
        }
        $op = ripht_fd_read($fd, 1)['data'];
        if ($op === 'x') {
            ripht_fd_write($fd, 'x');
            $end = microtime(true) + 60;
            while (microtime(true) < $end) {}
        }
        if ($op === 'p') {
            ripht_fd_write($fd, (string) getmypid());
        } elseif ($op === 'd') {
            ripht_fd_write($fd, (string) getcwd());
        } else {
            ripht_fd_write($fd, Acme\Text\slugify(CHILD_LABEL));
        }
        return 0;
    }
}"#,
    )?;
    fs::write(
        root.join("boot.php"),
        "<?php const CHILD_LABEL = 'Child Process';",
    )?;
    let missing = output(project, "without-floor", &address)?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("RuntimeFloorExtension"));
    let mut plain = spawn(project, "childless", &address)?;
    assert_eq!(
        get(&address, "/refused", &mut plain.0)?,
        "child_boot_unavailable"
    );
    plain.stop()?;
    for kind in ["child-limit", "child-program", "children-mismatch"] {
        let mismatch = output(project, kind, &address)?;
        let stderr = String::from_utf8_lossy(&mismatch.stderr);
        assert!(
            !mismatch.status.success(),
            "{kind} accepted a different child configuration"
        );
        assert!(stderr.contains("children:"), "{stderr}");
        assert!(
            !stderr.contains("autoload.php")
                && !stderr.contains("boot.php")
                && !stderr.contains("Task::")
        );
    }
    let pool = output(project, "pool", &address)?;
    assert!(
        pool.status.success(),
        "{}",
        String::from_utf8_lossy(&pool.stderr)
    );
    let mut server = spawn(project, "floor", &address)?;
    assert_eq!(
        get(&address, "/slug?title=Hello+Rust", &mut server.0)?,
        "hello-rust"
    );
    assert_eq!(
        get(&address, "/offload", &mut server.0)?,
        r#"{"status":0,"body":"HELLO"}"#
    );
    assert_eq!(get(&address, "/duplex", &mut server.0)?, "echo:ping");
    assert_eq!(get(&address, "/healthz", &mut server.0)?, "ok from rust");
    for _ in 0..2 {
        let waited = get(&address, "/poll?ms=200", &mut server.0)?;
        assert!(
            waited.parse::<u64>()? >= 150,
            "a poll for 200 ms ended after {waited} ms"
        );
    }
    let leaked = get(&address, "/leak", &mut server.0)?;
    let (leak_pid, handle) = leaked.split_once(' ').expect("pid and handle");
    assert!(
        handle.parse::<u64>().is_ok_and(|handle| handle > 0),
        "{leaked}"
    );
    let probe = get(&address, &format!("/probe?handle={handle}"), &mut server.0)?;
    let (probe_pid, read) = probe.split_once(' ').expect("pid and read");
    assert_eq!(leak_pid, probe_pid, "the probe reached another worker");
    assert!(read.contains("unknown_handle"), "{probe}");
    let child = get(&address, "/child", &mut server.0)?;
    assert_eq!(child, "child-process:0");
    assert_eq!(get(&address, "/capacity", &mut server.0)?, "child_capacity");
    let start = Instant::now();
    assert_eq!(get(&address, "/timeout", &mut server.0)?, "timed out");
    assert!(start.elapsed() < LIMIT, "the child ended");
    let abandoned = get(&address, "/abandon", &mut server.0)?;
    let pid = abandoned.parse::<i32>()?;
    assert!(pid > 0);

    assert_eq!(get(&address, "/child", &mut server.0)?, "child-process:0");
    // SAFETY: signal 0 checks the child pid without delivering a signal.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    let client = TcpStream::connect(&address)?;
    client.set_read_timeout(Some(LIMIT))?;
    let mut client = io::BufReader::new(client);
    client
        .get_mut()
        .write_all(b"GET /events HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let streaming_child = loop {
        let mut line = String::new();
        assert!(
            io::BufRead::read_line(&mut client, &mut line)? > 0,
            "missing event"
        );
        if let Some(pid) = line.strip_prefix("data: ") {
            break pid.trim().parse()?;
        }
    };
    drop(client);
    assert_exited(streaming_child);
    assert_eq!(get(&address, "/child", &mut server.0)?, "child-process:0");
    let _ = http_get(address.parse()?, "/owner");
    let orphan = fs::read_to_string(root.join("orphan"))?.parse::<i32>()?;
    assert_exited(orphan);
    let traced = root.join("traced-names");
    let deadline = Instant::now() + LIMIT;
    while fs::read_to_string(&traced).unwrap_or_default().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read_to_string(&traced)?, "Acme\\Text\\slugify");
    server.stop()?;

    let mut limited = spawn(project, "request-timeout", &address)?;
    assert_eq!(get(&address, "/healthz", &mut limited.0)?, "ok from rust");
    for _ in 0..8 {
        let ended = http_get(address.parse()?, "/poll").expect_err("the request times out");
        assert!(ended.to_string().starts_with("HTTP/1.0 504"), "{ended}");
    }
    limited.stop()?;

    fs::write(
        root.join("boot.php"),
        // The pause after writing `booted` keeps the second child booting when its request arrives.
        "<?php const CHILD_LABEL = 'Child Process'; const RECORD_PID = true; file_put_contents(__DIR__.'/booted', getmypid()); usleep(300000); touch(__DIR__.'/boot-ended');",
    )?;
    let mut warm = spawn(project, "ready-child", &address)?;
    let end = Instant::now() + LIMIT;
    let prespawned = loop {
        let written = fs::read_to_string(root.join("prespawned")).unwrap_or_default();
        if !written.is_empty() {
            break written;
        }
        assert!(Instant::now() < end, "the status shows no prespawned child");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(root.join("boot-ended").exists(), "a child still boots");
    assert_eq!(prespawned, "1");
    assert_eq!(get(&address, "/healthz", &mut warm.0)?, "ok from rust");
    let booted = root.join("booted");
    let mut previous = String::new();
    for _ in 0..2 {
        let end = Instant::now() + LIMIT;
        let pid = loop {
            if let Ok(pid) = fs::read_to_string(&booted)
                && !pid.is_empty()
                && pid != previous
            {
                break pid;
            }
            assert!(Instant::now() < end, "no booted child");
            std::thread::sleep(Duration::from_millis(10));
        };
        let entered = root.join("entered");
        assert!(!entered.exists());
        for stop in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the pid is this server's own waiting child.
            assert_eq!(unsafe { libc::kill(pid.parse()?, stop) }, 0);
        }
        assert_eq!(get(&address, "/ready-child", &mut warm.0)?, pid);
        assert_eq!(fs::read_to_string(&entered)?, pid);
        fs::remove_file(entered)?;
        previous = pid;
    }
    let app = root.canonicalize()?.display().to_string();
    assert_eq!(
        get(&address, "/directories", &mut warm.0)?,
        format!("{app} {app}"),
        "where a ready child and one started by the request start"
    );
    warm.stop()?;
    fs::remove_file(root.join("prespawned"))?;

    fs::write(
        root.join("boot.php"),
        "<?php file_put_contents(__DIR__.'/failed-pid', getmypid()); file_put_contents(__DIR__.'/failures', 'x', FILE_APPEND); exit(255);",
    )?;
    let log = root.join("stderr");
    let mut broken = Server(
        command(project, "ready-child", &address)
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log)?)
            .spawn()?,
    );
    assert_eq!(get(&address, "/healthz", &mut broken.0)?, "ok from rust");
    let end = Instant::now() + LIMIT;
    while fs::read_to_string(root.join("failures"))
        .unwrap_or_default()
        .len()
        < 4
    {
        assert!(Instant::now() < end, "a failed child was not tried again");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_exited(fs::read_to_string(root.join("failed-pid"))?.parse()?);
    assert_eq!(
        get(&address, "/child", &mut broken.0)?,
        ":255",
        "the request's own child runs the bootstrap file"
    );
    assert!(!root.join("prespawned").exists(), "no child booted");

    fs::remove_file(&booted)?;
    fs::write(
        root.join("repaired.php"),
        "<?php const CHILD_LABEL = 'Child Process'; file_put_contents(__DIR__.'/started-in', getcwd()); file_put_contents(__DIR__.'/pid', getmypid()); rename(__DIR__.'/pid', __DIR__.'/booted');",
    )?;
    let repaired = get(&address, "/repair", &mut broken.0)?;
    assert_eq!(
        fs::read_to_string(root.join("started-in"))?,
        app,
        "where a child starts while a request is in another directory"
    );
    assert_eq!(get(&address, "/ready-child", &mut broken.0)?, repaired);
    broken.stop()?;
    let stderr = fs::read_to_string(&log)?;
    let logged = stderr
        .lines()
        .filter(|line| line.contains("ready PHP child"))
        .collect::<Vec<_>>();
    assert_eq!(logged.len(), 2, "one failure and one recovery: {stderr}");
    assert!(logged[0].contains("exited with status 255"), "{stderr}");
    assert!(logged[1].contains("started after"), "{stderr}");

    fs::write(
        root.join("boot.php"),
        "<?php file_put_contents(__DIR__.'/waiting', getmypid()); sleep(120);",
    )?;
    let mut waiting = spawn(project, "ready-child", &address)?;
    assert_eq!(get(&address, "/healthz", &mut waiting.0)?, "ok from rust");
    let end = Instant::now() + LIMIT;
    let starting = loop {
        if let Ok(value) = fs::read_to_string(root.join("waiting"))
            && let Ok(pid) = value.parse()
        {
            break pid;
        }
        assert!(Instant::now() < end, "no child started");
        std::thread::sleep(Duration::from_millis(10));
    };
    // The worker ends this child 5 s after its start. Only then does a request without a
    // limit go on.
    // SAFETY: signal 0 checks this child's pid without sending it a signal.
    let still_boots = || unsafe { libc::kill(starting, 0) } == 0;
    assert_eq!(get(&address, "/timeout", &mut waiting.0)?, "timed out");
    assert!(still_boots(), "a task with 300 ms waited for the child");
    let worker = get(&address, "/pid", &mut waiting.0)?;
    // PHP counts CPU time on some systems, and the request then goes on.
    let _ = http_get(address.parse()?, "/one-second");
    assert!(still_boots(), "a request with 1 s waited for the child");
    assert_eq!(get(&address, "/pid", &mut waiting.0)?, worker);
    waiting.stop()?;
    assert_exited(starting);

    let released = unused_address()?;
    let refused = output(project, "mismatch", &released)?;
    assert_released("mismatch", &released)?;
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success());
    let display = stderr.lines().next().unwrap_or_default();
    let display = display.split(" | ").next().unwrap_or_default();
    assert!(display.contains("kind=Host"), "{stderr}");
    assert!(
        display.contains(r#"expected "echo@1.0.0;jobs@1.0.0;ripht-runtime-floor@1.1.0""#),
        "{stderr}"
    );
    assert!(
        display.contains(r#"reported "echo@1.0.0;ripht-runtime-floor@1.1.0""#),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "Register the same App::function, App::class, App::extensions and App::children"
        ),
        "{stderr}"
    );

    let released = unused_address()?;
    let collided = output(project, "collision", &released)?;
    assert_released("collision", &released)?;
    let stderr = String::from_utf8_lossy(&collided.stderr);
    assert!(!collided.status.success(), "{stderr}");
    assert!(
        stderr.contains(r"PHP function `Acme\Text\slugify` is also registered by extension `"),
        "{stderr}"
    );

    Ok(())
}

/// `send()`, `output()` and the bundled plan refuse an app with extensions,
/// and a clone keeps them; `send()` refuses one with PHP children too.
fn in_process_refusals(root: &Path) -> Result<(), Box<dyn Error>> {
    let app = App::discover(root)?.extensions(|| ExtensionSet::new().add(Health).build());
    let clone = app.clone();
    let refusals = [
        clone.get("/").send(),
        app.command(["--quiet"]).output(),
        #[cfg(feature = "native")]
        App::discover(root)?
            .children(ripht::advanced::extension::ChildBoot::new(
                "vendor/autoload.php",
                "Task::run",
            ))
            .get("/")
            .send(),
    ];
    for refused in refusals {
        assert_eq!(
            refused.expect_err("only workers run them").to_string(),
            "extensions and PHP children run only in served workers: use App::serve or App::pool"
        );
    }
    let runtime = ripht::app::RuntimeIdentity::new(
        ripht::execution::PHP_VERSION,
        format!("sha256:{}", "f".repeat(64)),
    )?;
    let planned = ripht::advanced::app::plan(app, ripht::EnvVars::builder().build()?, runtime);
    assert!(
        matches!(&planned, Err(ripht::Error::Serve(error)) if error.kind() == ServeErrorKind::Extensions),
        "{planned:?}"
    );
    Ok(())
}

fn extensions_for(kind: &str) -> Result<RegisteredExtensions, ExtensionError> {
    let worker = in_worker();
    let set = ExtensionSet::new().add(Health);
    match kind {
        "parent-build-error" => set.add(Broken).build(),
        "worker-build-error" if worker => set.add(Broken).build(),
        #[cfg(feature = "native")]
        "floor" | "ready-child" | "pool" | "childless" | "request-timeout"
        | "children-mismatch" | "child-limit" | "child-program" => set
            .add(ripht::advanced::extension::RuntimeFloorExtension)
            .add(worker_extensions::Jobs)
            .add(worker_extensions::Echo)
            .build(),
        #[cfg(feature = "native")]
        "mismatch" if worker => set
            .add(ripht::advanced::extension::RuntimeFloorExtension)
            .add(worker_extensions::Echo)
            .build(),
        #[cfg(feature = "native")]
        "mismatch" => set
            .add(ripht::advanced::extension::RuntimeFloorExtension)
            .add(worker_extensions::Jobs)
            .add(worker_extensions::Echo)
            .build(),
        #[cfg(feature = "native")]
        "collision" => set.add(worker_extensions::Colliding).build(),
        _ => set.build(),
    }
}

fn child(kind: &str, address: &str) -> Result<(), Box<dyn Error>> {
    if std::env::var_os(PARENT_PID_ENV).is_none() {
        // SAFETY: the child is single-threaded here; nothing else reads the
        // environment until it has been set.
        unsafe { std::env::set_var(PARENT_PID_ENV, std::process::id().to_string()) };
    }
    let owned_kind = kind.to_owned();
    let root = std::env::var_os("RIPHT_TEST_APP_ROOT").expect("test app root");
    let app = App::discover(root)?.extensions(move || extensions_for(&owned_kind));
    #[cfg(feature = "native")]
    let app = if matches!(kind, "floor" | "ready-child" | "pool" | "collision") {
        let php = ripht::PhpNamespace::new("Acme\\Text")?;
        let slugify = php.function("slugify", ["text"], |text: &str| {
            text.split_whitespace()
                .collect::<Vec<_>>()
                .join("-")
                .to_lowercase()
        })?;
        app.functions([slugify])?
            .trace(ripht::execution::TracePatterns::new().include("Acme\\Text\\slugify"))
    } else {
        app
    };

    if matches!(kind, "routes" | "parent-build-error" | "worker-build-error") {
        return app
            .serve(address)
            .workers(1)
            .run()
            .map_err(|error| report(error).into());
    }

    #[cfg(feature = "native")]
    let app = if matches!(
        kind,
        "floor" | "ready-child" | "pool" | "without-floor" | "child-limit" | "child-program"
    ) || kind == "children-mismatch" && !in_worker()
    {
        let worker = in_worker();
        let root = if worker { app.root() } else { Path::new(".") };
        let entry = if worker && kind == "child-program" {
            "Task::other"
        } else {
            "Task::run"
        };
        let max_active = if worker && kind == "child-limit" {
            1
        } else {
            2
        };
        let boot = ripht::advanced::extension::ChildBoot::new(root.join("autoload.php"), entry)
            .bootstrap(root.join("boot.php"));
        app.children(
            boot.max_active(max_active)
                .prespawn(usize::from(kind == "ready-child")),
        )
    } else {
        app
    };
    if std::env::var_os("RIPHT_CHILD_SPARE").as_deref() == Some(std::ffi::OsStr::new("1")) {
        // A stop that reaches a child before Ripht runs in it is the host's too.
        #[cfg(unix)]
        // SAFETY: raise sends this process a signal and touches no memory.
        unsafe {
            libc::raise(libc::SIGTERM)
        };
        return app.serve(address).run().map_err(Into::into);
    }
    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        #[cfg(feature = "native")]
        if kind == "pool" {
            use axum::{
                body::{Body, to_bytes},
                http::Request,
            };
            use tower::ServiceExt;
            let pool = app.pool().workers(1).start().await?;
            let response = pool
                .service()
                .oneshot(
                    Request::get("/child")
                        .header("host", "localhost")
                        .extension(axum::extract::ConnectInfo(ripht::tower::Connection::new(
                            "127.0.0.1:1234".parse()?,
                            address.parse()?,
                            false,
                        )))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(
                to_bytes(response.into_body(), 128).await?,
                "child-process:0"
            );
            pool.shutdown(ripht::ShutdownRequest::graceful().build()?)
                .await?;
            return Ok(());
        }
        if kind == "retry" {
            let occupied = TcpListener::bind("127.0.0.1:0")?;
            let taken = occupied.local_addr()?.to_string();
            match app.clone().serve(taken.as_str()).workers(1).start().await {
                Ok(_) => return Err("an occupied address served".into()),
                Err(error) => println!("occupied refused: {}", report(error)),
            }
        }
        let mut serving = app.serve(address).workers(1);
        if kind == "request-timeout" {
            serving = serving.request_timeout(Duration::from_millis(400));
        }
        let server = serving.start().await.map_err(report)?;
        if kind == "retry" {
            let local = server.local_address();
            let served = tokio::task::spawn_blocking(move || http_get(local, "/healthz")).await??;
            println!("retry served: {served}");
        }
        let mut facts = server.control().subscribe_facts();
        for worker in server.control().snapshot()?.workers() {
            record_prespawned(worker);
        }
        tokio::spawn(async move {
            while let Ok(fact) = facts.receive().await {
                match fact {
                    HostFact::RequestTraced(request) if !request.trace.names.is_empty() => {
                        let _ = fs::write("app/traced-names", request.trace.names.join(","));
                    }
                    HostFact::WorkerChanged(worker) => record_prespawned(&worker),
                    _ => {}
                }
            }
        });
        if !matches!(
            kind,
            "retry" | "children-mismatch" | "child-limit" | "child-program"
        ) {
            #[cfg(unix)]
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?
                .recv()
                .await;
            // A Windows child waits here until `Server::stop` ends it.
            #[cfg(windows)]
            std::future::pending::<()>().await;
        }
        server
            .shutdown(ripht::ShutdownRequest::graceful().build()?)
            .await?;
        Ok::<(), Box<dyn Error>>(())
    })
}

/// Writes how many prespawned children the worker's status shows, once it
/// shows any.
fn record_prespawned(worker: &WorkerStatus) {
    if worker.children_ready_at_start > 0 {
        let _ = fs::write("app/prespawned", worker.children_ready_at_start.to_string());
    }
}

/// The error's kind and text on stderr, where the parent test reads them.
fn report(error: ripht::Error) -> String {
    let kind = match &error {
        ripht::Error::Serve(serve) => format!("{:?}", serve.kind()),
        _ => "other".to_owned(),
    };
    let mut text = format!("kind={kind} {error}");
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text.push_str(&format!(" | {cause}"));
        source = cause.source();
    }
    eprintln!("{text}");
    text
}

fn write_app(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root.join("public"))?;
    fs::create_dir_all(root.join("bin"))?;
    fs::write(root.join("composer.json"), "{}")?;
    fs::write(root.join("bin/console"), "<?php echo 'console';")?;
    fs::write(
        root.join("public/index.php"),
        r#"<?php

declare(strict_types=1);

function read_reply(int $handle): string
{
    $reply = '';
    while (true) {
        $read = ripht_fd_read($handle, 65536);
        if (($read['ok'] ?? false) === true) {
            if ($read['data'] === '') {
                return $reply;
            }
            $reply .= $read['data'];
            continue;
        }
        ripht_fd_arm($handle, true, false);
        $polled = ripht_fd_poll(5_000_000_000);
        if (($polled['ok'] ?? false) !== true) {
            return $reply . '!' . json_encode([$read, $polled]);
        }
    }
}

$path = parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH);

if ($path === '/slug') {
    echo \Acme\Text\slugify($_GET['title'] ?? '');
    exit;
}

if ($path === '/offload') {
    ripht_fd_open();
    $call = ripht_offload_call('upper', 'hello');
    $reply = read_reply($call['handle']);
    ripht_fd_close($call['handle']);
    echo json_encode(['status' => ord($reply[0]), 'body' => substr($reply, 1)]);
    exit;
}

if ($path === '/duplex') {
    ripht_fd_open();
    $open = ripht_duplex_open('echo');
    ripht_fd_write($open['handle'], 'ping');
    ripht_fd_shutdown_write($open['handle']);
    echo read_reply($open['handle']);
    ripht_fd_close($open['handle']);
    exit;
}

if ($path === '/poll') {
    ripht_fd_open();
    $start = hrtime(true);
    ripht_fd_poll(isset($_GET['ms']) ? (int) $_GET['ms'] * 1_000_000 : null);
    echo intdiv(hrtime(true) - $start, 1_000_000);
    exit;
}

if ($path === '/pid') {
    exit((string) getmypid());
}

if ($path === '/one-second') {
    set_time_limit(1);
    ripht_process_run();
    exit;
}

if ($path === '/leak') {
    ripht_fd_open();
    echo getmypid(), ' ', ripht_duplex_open('echo')['handle'];
    exit;
}

if ($path === '/probe') {
    echo getmypid(), ' ', json_encode(ripht_fd_read((int) $_GET['handle'], 16));
    exit;
}

if ($path === '/capacity') {
    $recursive = [];
    $recursive['timeout_ms'] = &$recursive;
    foreach ([['timeout_ms' => 0], ['timeout_ms' => 3_600_001], ['unexpected' => 1], $recursive] as $options) {
        if (ripht_process_run($options)['reason'] !== 'invalid_options') {
            exit('invalid child options accepted');
        }
    }
    ripht_process_run();
    ripht_process_run();
    echo ripht_process_run()['reason'];
    exit;
}
if ($path === '/owner' || $path === '/events') {
    $run = ripht_process_run();
    ripht_fd_write($run['handle'], 'x');
    if (ripht_fd_read($run['handle'], 1)['data'] === 'x') {
        if ($path === '/events') {
            header('Content-Type: text/event-stream');
            echo "data: {$run['pid']}\n\n";
            flush();
            ripht_process_reap($run['pid']);
            exit;
        }
        file_put_contents(dirname(__DIR__).'/orphan', $run['pid']);
        ripht_process_hard_exit();
    }
    exit;
}
if ($path === '/timeout') {
    $task = ripht_process_run(['timeout_ms' => 300]);
    ripht_fd_write($task['handle'], 'x');
    $result = ripht_process_reap($task['pid']);
    echo ($result['timed_out'] ?? false) ? 'timed out' : json_encode($result);
    exit;
}
if ($path === '/abandon') {
    echo ripht_process_run()['pid'];
    exit;
}
if ($path === '/refused') {
    echo ripht_process_run()['reason'];
    exit;
}
if ($path === '/ready-child' || $path === '/child') {
    putenv('RIPHT_REQUEST_LOCAL=request');
}
if ($path === '/ready-child') {
    $run = ripht_process_run();
    ripht_fd_write($run['handle'], 'p');
    echo read_reply($run['handle']);
    ripht_process_reap($run['pid']);
    exit;
}
if ($path === '/directories') {
    chdir(sys_get_temp_dir());
    $directories = [];
    foreach ([ripht_process_run(), ripht_process_run()] as $run) {
        ripht_fd_write($run['handle'], 'd');
        $directories[] = read_reply($run['handle']);
        ripht_process_reap($run['pid']);
    }
    echo implode(' ', $directories);
    exit;
}
if ($path === '/repair') {
    $root = dirname(__DIR__);
    chdir(sys_get_temp_dir());
    rename("$root/repaired.php", "$root/boot.php");
    for ($tries = 0; $tries < 1000 && !is_file("$root/booted"); $tries++) {
        usleep(10_000);
    }
    echo file_get_contents("$root/booted");
    exit;
}
if ($path === '/child') {
    $run = ripht_process_run();
    if (!$run['ok']) {
        echo json_encode($run);
        exit;
    }
    ripht_fd_write($run['handle'], 'y');
    echo read_reply($run['handle']), ':', ripht_process_reap($run['pid'])['exit'];
    exit;
}

echo 'php-root';
"#,
    )
}

/// The failed child left its address free and no worker of its own behind.
#[cfg(unix)]
fn assert_released(kind: &str, address: &str) -> Result<(), Box<dyn Error>> {
    TcpListener::bind(address)?;
    let end = Instant::now() + LIMIT;
    let leftover = loop {
        let found = Command::new("pgrep")
            .args(["-f", "--", &format!("{CHILD_FLAG} {kind} {address}")])
            .output()?;
        // 3: `pgrep` could not read the process list, which can change as it reads.
        if found.status.code() != Some(3) || Instant::now() >= end {
            break found;
        }
    };
    assert_eq!(
        leftover.status.code(),
        Some(1),
        "pgrep found processes or failed: stdout {} stderr {}",
        String::from_utf8_lossy(&leftover.stdout),
        String::from_utf8_lossy(&leftover.stderr)
    );
    Ok(())
}

/// The failed child left its address free; its workers ran in a job that
/// ended with it.
#[cfg(windows)]
fn assert_released(_kind: &str, address: &str) -> Result<(), Box<dyn Error>> {
    TcpListener::bind(address)?;
    Ok(())
}

fn unused_address() -> io::Result<String> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.to_string())
}

#[cfg(all(feature = "native", unix))]
fn assert_exited(pid: i32) {
    assert!(pid > 0);
    let end = Instant::now() + LIMIT;
    // SAFETY: signal 0 checks this child's pid without sending it a signal.
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(Instant::now() < end, "task {pid} survived");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
}

fn command(dir: &Path, kind: &str, address: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("the test binary"));
    command
        .current_dir(dir)
        .env("RIPHT_TEST_APP_ROOT", dir.join("app"))
        .env("RIPHT_REQUEST_LOCAL", "baseline")
        .args([CHILD_FLAG, kind, address])
        .stdin(Stdio::null());
    command
}

struct Server(Child);

impl Server {
    /// Ends the server: a Windows server drains only on a console event, which
    /// needs a console the test runner may not have.
    #[cfg(windows)]
    fn stop(mut self) -> io::Result<()> {
        self.0.kill()?;
        self.0.wait().map(drop)
    }

    /// SIGTERM drains the server, which then exits cleanly.
    #[cfg(unix)]
    fn stop(mut self) -> io::Result<()> {
        // SAFETY: the pid is this test's own child process.
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.0.try_wait()? {
                if status.success() {
                    return Ok(());
                }
                return Err(io::Error::other(format!("server exited with {status}")));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "server did not stop",
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(dir: &Path, kind: &str, address: &str) -> io::Result<Server> {
    command(dir, kind, address)
        .stdout(Stdio::null())
        .spawn()
        .map(Server)
}

fn output(dir: &Path, kind: &str, address: &str) -> io::Result<Output> {
    let mut child = command(dir, kind, address)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output()
}

fn get(address: &str, path: &str, child: &mut Child) -> io::Result<String> {
    let address: SocketAddr = address.parse().expect("a socket address");
    let deadline = Instant::now() + LIMIT;
    loop {
        match http_get(address, path) {
            Ok(body) => return Ok(body),
            Err(error) => {
                if Instant::now() >= deadline || child.try_wait()?.is_some() {
                    return Err(error);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn http_get(address: SocketAddr, path: &str) -> io::Result<String> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(500))?;
    stream.set_read_timeout(Some(LIMIT))?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| io::Error::other(format!("no header end: {response}")))?;
    if !head.starts_with("HTTP/1.0 200") && !head.starts_with("HTTP/1.1 200") {
        return Err(io::Error::other(format!("{head}\n{body}")));
    }
    Ok(body.to_owned())
}
