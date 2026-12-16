//! `App::extensions` on a served app: Rust routes beside PHP and, with
//! `native-functions`, offload jobs, duplex endpoints and extension natives in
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

use ripht::advanced::extension::{MountPrefix, Router, routing};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use ripht::{App, ServeErrorKind};

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);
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

/// Mounts `/healthz`, answered by Rust.
struct Health;

impl EngineExtension for Health {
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

impl EngineExtension for Broken {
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

#[cfg(feature = "native-functions")]
mod worker_extensions {
    use std::ffi::c_void;
    use std::io::{Read, Write};

    use ripht::PhpValue;
    use ripht::advanced::execution::native::{self, ArgInfo, Function, NativeType, ReturnValue};
    use ripht::advanced::extension::DuplexSocket;
    use ripht::extension::{
        Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionRegistry,
    };

    use super::{ONE, name};

    fn upper(input: &[u8]) -> Result<Vec<u8>, String> {
        Ok(input.to_ascii_uppercase())
    }

    /// Registers the offload job `upper`.
    pub struct Jobs;

    impl EngineExtension for Jobs {
        fn descriptor(&self) -> ExtensionDescriptor {
            ExtensionDescriptor::new(name("jobs"), ONE).declares(Capability::Offload)
        }

        fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
            registry.offload()?.job("upper", upper)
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

    /// Registers the duplex endpoint `echo`, which answers `echo:` plus what it
    /// read once PHP shuts its write side.
    pub struct Echo;

    impl EngineExtension for Echo {
        fn descriptor(&self) -> ExtensionDescriptor {
            ExtensionDescriptor::new(name("echo"), ONE).declares(Capability::Duplex)
        }

        fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
            registry.duplex()?.endpoint("echo", echo)
        }
    }

    unsafe extern "C" fn zif_slugify(execute_data: *mut c_void, return_value: *mut ReturnValue) {
        // SAFETY: PHP supplies both pointers for this active native invocation;
        // `invoke` validates them and contains Rust panics.
        let _ = unsafe {
            native::invoke(execute_data, return_value, PhpValue::Null, |_call| {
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

    impl EngineExtension for Colliding {
        fn descriptor(&self) -> ExtensionDescriptor {
            ExtensionDescriptor::new(name("colliding"), ONE).declares(Capability::PhpNative)
        }

        fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
            registry.php()?.functions(&COLLIDING)
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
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
    assert!(stdout.contains("Address already in use"), "{stdout}");
    assert!(stdout.contains("retry served: ok from rust"), "{stdout}");

    #[cfg(feature = "native-functions")]
    worker_scenarios(project.path())?;

    Ok(())
}

#[cfg(feature = "native-functions")]
fn worker_scenarios(project: &Path) -> Result<(), Box<dyn Error>> {
    let root = project.join("app");
    let address = unused_address()?;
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
    let fork = get(&address, "/fork", &mut server.0)?;
    assert!(fork.contains("fork_entry_unwired"), "{fork}");
    let traced = root.join("traced-names");
    let deadline = Instant::now() + Duration::from_secs(8);
    while !traced.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read_to_string(&traced)?, "Acme\\Text\\slugify");
    server.stop()?;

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
        stderr.contains("Register the same App::function, App::class and App::extensions"),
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
/// and a clone keeps them.
fn in_process_refusals(root: &Path) -> Result<(), Box<dyn Error>> {
    let app = App::discover(root)?.extensions(|| ExtensionSet::default().extension(Health).build());
    let clone = app.clone();
    for refused in [clone.get("/").send(), app.command(["--quiet"]).output()] {
        assert!(
            matches!(
                &refused,
                Err(ripht::Error::Request(
                    ripht::app::AppRequestError::ExtensionsNeedServe
                ))
            ),
            "{refused:?}"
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
    let set = ExtensionSet::default().extension(Health);
    match kind {
        "parent-build-error" => set.extension(Broken).build(),
        "worker-build-error" if worker => set.extension(Broken).build(),
        #[cfg(feature = "native-functions")]
        "floor" => set
            .extension(ripht::advanced::extension::RuntimeFloorExtension)
            .extension(worker_extensions::Jobs)
            .extension(worker_extensions::Echo)
            .build(),
        #[cfg(feature = "native-functions")]
        "mismatch" if worker => set
            .extension(ripht::advanced::extension::RuntimeFloorExtension)
            .extension(worker_extensions::Echo)
            .build(),
        #[cfg(feature = "native-functions")]
        "mismatch" => set
            .extension(ripht::advanced::extension::RuntimeFloorExtension)
            .extension(worker_extensions::Jobs)
            .extension(worker_extensions::Echo)
            .build(),
        #[cfg(feature = "native-functions")]
        "collision" => set.extension(worker_extensions::Colliding).build(),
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
    let app = App::discover("app")?.extensions(move || extensions_for(&owned_kind));
    #[cfg(feature = "native-functions")]
    let app = if matches!(kind, "floor" | "collision") {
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

    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        if kind == "retry" {
            let occupied = TcpListener::bind("127.0.0.1:0")?;
            let taken = occupied.local_addr()?.to_string();
            match app.clone().serve(taken.as_str()).workers(1).start().await {
                Ok(_) => return Err("an occupied address served".into()),
                Err(error) => println!("occupied refused: {}", report(error)),
            }
        }
        let server = app
            .serve(address)
            .workers(1)
            .start()
            .await
            .map_err(report)?;
        if kind == "retry" {
            let local = server.local_address();
            let served = tokio::task::spawn_blocking(move || http_get(local, "/healthz")).await??;
            println!("retry served: {served}");
        }
        let mut facts = server.control().subscribe_facts();
        tokio::spawn(async move {
            while let Ok(fact) = facts.receive().await {
                if let ripht::host::HostFact::RequestTrace(request) = fact
                    && !request.trace.names.is_empty()
                {
                    let _ = fs::write("app/traced-names", request.trace.names.join(","));
                }
            }
        });
        if kind != "retry" {
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            terminate.recv().await;
        }
        server
            .shutdown(ripht::ShutdownRequest::graceful().build()?)
            .await?;
        Ok::<(), Box<dyn Error>>(())
    })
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

if ($path === '/leak') {
    ripht_fd_open();
    echo getmypid(), ' ', ripht_duplex_open('echo')['handle'];
    exit;
}

if ($path === '/probe') {
    echo getmypid(), ' ', json_encode(ripht_fd_read((int) $_GET['handle'], 16));
    exit;
}

if ($path === '/fork') {
    echo json_encode(ripht_process_run());
    exit;
}

echo 'php-root';
"#,
    )
}

/// The failed child left its address free and no worker of its own behind.
fn assert_released(kind: &str, address: &str) -> Result<(), Box<dyn Error>> {
    TcpListener::bind(address)?;
    let leftover = Command::new("pgrep")
        .args(["-f", "--", &format!("{CHILD_FLAG} {kind} {address}")])
        .output()?;
    assert_eq!(
        leftover.status.code(),
        Some(1),
        "pgrep found processes or failed: stdout {} stderr {}",
        String::from_utf8_lossy(&leftover.stdout),
        String::from_utf8_lossy(&leftover.stderr)
    );
    Ok(())
}

fn unused_address() -> io::Result<String> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.to_string())
}

fn command(dir: &Path, kind: &str, address: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("the test binary"));
    command
        .current_dir(dir)
        .args([CHILD_FLAG, kind, address])
        .stdin(Stdio::null());
    command
}

struct Server(Child);

impl Server {
    fn stop(mut self) -> io::Result<()> {
        // SAFETY: the pid is this test's own child process.
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(15);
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
    let deadline = Instant::now() + Duration::from_secs(15);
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
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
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
