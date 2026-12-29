use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Only a hang takes this long.
const LIMIT: Duration = Duration::from_secs(30);

/// Variables that tell a worker or a PHP child how to start. Windows ignores case
/// in their names.
#[cfg(unix)]
const RESERVED: &[&str] = &[
    "RIPHT_WORKER_ROLL",
    "RIPHT_WORKER_CHILD_ENTRY",
    #[cfg(feature = "native")]
    "RIPHT_CHILD_PROCESS",
];
#[cfg(windows)]
const RESERVED: &[&str] = &[
    "ripht_worker",
    "RIPHT_SERVER_INSTANCE",
    #[cfg(feature = "native")]
    "Ripht_Child_Process",
];

fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).is_some_and(|arg| arg == "--linked-server") {
        return child_main(&args);
    }

    let project = tempfile::tempdir()?;
    let root = project.path().join("app");
    fs::create_dir_all(root.join("public"))?;
    fs::write(root.join("composer.json"), "{}")?;
    let error_log = project.path().join("php-errors.log");
    fs::write(
        project.path().join("php.ini"),
        format!(
            "variables_order=EGPCS\ndisplay_errors=0\nlog_errors=1\nerror_log=\"{}\"\n",
            error_log.display()
        ),
    )?;
    fs::write(
        root.join("public/index.php"),
        r#"<?php
        if (isset($_GET['fatal'])) {
            if ($_GET['fatal'] !== '1') {
                ini_set('display_errors', '1');
            }
            if ($_GET['fatal'] === 'not_found') {
                http_response_code(404);
            }
            if ($_GET['fatal'] === 'sent') {
                http_response_code(201);
                echo 'sent';
                flush();
            }
            undefined_function_here();
        }
        if (isset($_GET['reserved'])) {
            exit('reserved:' . implode(' ', preg_grep('/^RIPHT_/i', array_keys(getenv()))));
        }
        if (isset($_GET['drain'])) {
            $root = dirname(__DIR__);
            touch($root . '/request-started');
            $until = microtime(true) + 60;
            while (!file_exists($root . '/request-release') && microtime(true) < $until) {
                usleep(10000);
                clearstatcache();
            }
        }
        $mode = getenv('APP_ENV');
        $reported = function_exists('Greeter\mode') ? \Greeter\mode($mode) : $mode;
        if (class_exists('Greeter\Visits')) {
            $visits = new \Greeter\Visits($reported);
            $visits->add();
            $visits->add();
            $reported = $visits->label();
        }
        echo implode(':', [getmypid(), PHP_SAPI, $reported, $_ENV['APP_ENV'] ?? '',
            $_SERVER['APP_ENV'] ?? '', getenv('CALLER_ONLY') === false ? 'missing' : 'present',
            file_exists('index.php') ? getcwd() : 'index.php not found in ' . getcwd()]);"#,
    )?;

    let reported = if cfg!(feature = "native") {
        "PRODUCTION x2"
    } else {
        "production"
    };
    let directory = root.join("public").canonicalize()?;
    let directory = directory.to_str().unwrap().trim_start_matches(r"\\?\");
    let expected = format!(":embed:{reported}:production:production:missing:{directory}");
    let expected = expected.as_str();
    // A Windows server drains on a console event instead, which
    // `app_server_windows` covers.
    #[cfg(unix)]
    for (signal, kind) in [(libc::SIGINT, "int"), (libc::SIGTERM, "term")] {
        let address = unused_address()?;
        let mut child = spawn(project.path(), address, kind)?;
        let first = response(address, &mut child.0)?;
        let second = response(address, &mut child.0)?;
        assert!(first.ends_with(expected));
        assert!(second.ends_with(expected));
        assert_ne!(first, second, "max_requests recycles the worker");
        let draining = request(address, &mut child.0, "/?drain=1")?;
        let deadline = Instant::now() + LIMIT;
        while !root.join("request-started").is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(root.join("request-started").is_file());
        assert_eq!(
            unsafe { libc::kill(-(child.0.id() as libc::pid_t), signal) },
            0
        );
        fs::write(root.join("request-release"), "")?;
        assert!(read_response(draining)?.ends_with(expected));
        fs::remove_file(root.join("request-started"))?;
        fs::remove_file(root.join("request-release"))?;
        wait_for_exit(&mut child.0)?;
        assert!(TcpStream::connect(address).is_err());
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let error = ripht::App::discover(&root)?
            .serve("127.0.0.1:0")
            .run()
            .unwrap_err();
        assert!(matches!(error, ripht::Error::Serve(error)
            if error.kind() == ripht::ServeErrorKind::NestedRuntime));
        let error = ripht::App::discover(&root)?
            .serve("localhost:8000")
            .start()
            .await
            .err()
            .expect("a hostname is not a numeric listener");
        assert!(matches!(error, ripht::Error::Serve(error)
            if error.kind() == ripht::ServeErrorKind::Address && error.source().is_some()
                && error.to_string().contains("\"localhost:8000\"")));
        let error = ripht::App::discover(&root)?
            .serve("127.0.0.1:0")
            .workers(0)
            .start()
            .await
            .err()
            .expect("the pool needs at least one worker");
        assert!(matches!(error, ripht::Error::Serve(error)
            if error.kind() == ripht::ServeErrorKind::Pool));
        Ok::<(), ripht::Error>(())
    })?;

    let address = unused_address()?;
    let mut child = spawn(project.path(), address, "async")?;
    let healthy = response(address, &mut child.0)?;
    assert!(healthy.ends_with(expected), "{healthy}");
    let mut reserved = String::new();
    request(address, &mut child.0, "/?reserved=1")?.read_to_string(&mut reserved)?;
    assert!(
        reserved.ends_with("reserved:"),
        "an app set a variable Ripht starts processes with: {reserved}"
    );
    for (case, status, displayed) in [
        ("1", 500, false),
        ("display", 500, true),
        ("not_found", 404, true),
        ("sent", 201, true),
    ] {
        let mut fatal = String::new();
        request(address, &mut child.0, &format!("/?fatal={case}"))?.read_to_string(&mut fatal)?;
        assert!(
            fatal.starts_with(&format!("HTTP/1.1 {status} "))
                || fatal.starts_with(&format!("HTTP/1.0 {status} ")),
            "{case}: {fatal}"
        );
        assert_eq!(
            fatal.contains("undefined_function_here"),
            displayed,
            "{fatal}"
        );
        assert_eq!(response(address, &mut child.0)?, healthy);
    }
    let logged = fs::read_to_string(&error_log)?;
    assert!(logged.contains("undefined_function_here"), "{logged}");
    stop(&mut child.0)?;

    for configured in [false, true] {
        if configured {
            fs::write(
                root.join("ripht.toml"),
                "[serve.trace]\ninclude = [\"getmypid\"]\n",
            )?;
        }
        let address = unused_address()?;
        let mut child = spawn(project.path(), address, "trace")?;
        let traced = root.join("traced-names");
        let deadline = Instant::now() + LIMIT;
        // The child subscribes just after it starts listening, so an early
        // request can finish before the subscription exists.
        while fs::read_to_string(&traced).unwrap_or_default().is_empty()
            && Instant::now() < deadline
        {
            assert!(response(address, &mut child.0)?.ends_with(expected));
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(fs::read_to_string(&traced)?, "implode");
        stop(&mut child.0)?;
        fs::remove_file(&traced)?;
        if configured {
            fs::remove_file(root.join("ripht.toml"))?;
        }
    }

    let address = unused_address()?;
    let mut child = spawn(project.path(), address, "send first")?;
    assert!(response(address, &mut child.0)?.ends_with(expected));
    stop(&mut child.0)?;

    let output = command(project.path(), unused_address()?, "worker")
        .env(ripht_php_worker::WORKER_ENV, ripht_php_worker::WORKER_TOKEN)
        .output()?;
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr)?;
    assert!(error.contains("run_application_worker"), "{error}");

    #[cfg(unix)]
    {
        // A program that serves instead ends too, because the address is taken.
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut worker = command(project.path(), listener.local_addr()?, "async")
            .env(ripht_php_worker::WORKER_ENV, "worker-v11")
            .env("RIPHT_LINKED_WORKER", "1")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let init = br#"{"protocol":11}"#;
        let mut stdin = worker.stdin.take().expect("stdin");
        stdin.write_all(&(init.len() as u32).to_be_bytes())?;
        stdin.write_all(init)?;
        drop(stdin);
        let output = worker.wait_with_output()?;
        let error = String::from_utf8(output.stderr)?;
        let version = ripht_php_worker::WORKER_TOKEN.trim_start_matches("worker-v");
        assert!(
            error.contains(&format!("expected: {version}, actual: 11")),
            "a worker names its version and its host's: {error}"
        );
    }

    // A Windows worker's frames travel over named pipes, so its stdout
    // cannot break the handshake.
    #[cfg(unix)]
    {
        let output = command(project.path(), unused_address()?, "stdout").output()?;
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr)?;
        assert!(error.contains("ready"), "{error}");
        assert!(error.contains("stdout"), "{error}");
    }

    #[cfg(feature = "native")]
    {
        let output = command(project.path(), unused_address()?, "mismatch").output()?;
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("worker extension mismatch"), "{error}");
    }

    Ok(())
}

#[cfg(feature = "native")]
struct Visits {
    mode: String,
    count: i64,
}

fn child_main(args: &[String]) -> Result<(), Box<dyn Error>> {
    assert_eq!(args[3], "relative root");
    assert_eq!(std::env::var("APP_ENV")?, "local");
    assert!(Path::new("app/composer.json").is_file());
    eprintln!("server prelude");
    if args[4] == "stdout" {
        println!("stdout prelude");
        io::stdout().flush()?;
    }
    let ini = std::env::current_dir()?.join("php.ini");
    let env_vars = ripht::EnvVars::builder()
        .values("application", [("APP_ENV", "production")])
        .values("ini", [("PHPRC", ini)])
        .values("reserved", RESERVED.iter().map(|name| (*name, "1")))
        .build()?;
    let app = ripht::App::discover("app")?.env_vars(env_vars);
    let app = if args[4] == "trace" {
        app.load_config()?
            .trace(ripht::execution::TracePatterns::new().include("implode"))
    } else {
        app
    };
    let serves_async = matches!(args[4].as_str(), "async" | "trace");
    #[cfg(feature = "native")]
    let app = {
        let parameter =
            if args[4] == "mismatch" && ripht::advanced::serve::php_worker::is_worker_process() {
                "environment"
            } else {
                "mode"
            };
        let visits = ripht::PhpNamespace::new("Greeter")?
            .class::<Visits>("Visits")?
            .constructor(["mode"], |mode: &str| Visits {
                mode: mode.to_owned(),
                count: 0,
            })?
            .method("add", [], |visits: &mut Visits| visits.count += 1)?
            .method("label", [], |visits: &Visits| {
                format!("{} x{}", visits.mode, visits.count)
            })?;
        app.function(ripht::PhpFunction::new(
            "Greeter\\mode",
            [parameter],
            |mode: &str| mode.to_uppercase(),
        )?)?
        .class(visits)?
    };
    if args[4] == "send first" {
        // It runs in the worker too, which executes the same `main`.
        assert_eq!(app.get("/").send()?.status(), 200);
    }
    if serves_async {
        #[cfg(feature = "native")]
        let dispatched = ripht::worker::dispatch_with(&app)?;
        #[cfg(not(feature = "native"))]
        let dispatched = ripht::worker::dispatch()?;
        if dispatched {
            return Ok(());
        }
    }
    let max_requests = if args[4] == "async" { 20 } else { 1 };
    let mut builder = app
        .serve(args[2].as_str())
        .workers(1)
        .max_requests(max_requests);
    if args[4] == "stdout" {
        // Only an executed worker's protocol stream is the stdout `main`
        // writes to; a forked worker's is a pipe the host hands it later.
        builder = builder.process_model(ripht::ProcessModel::Exec);
    }
    if serves_async {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        return runtime.block_on(async move {
            #[cfg(unix)]
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let server = builder.start().await?;
            if args[4] == "trace" {
                let mut facts = server.control().subscribe_facts();
                tokio::spawn(async move {
                    while let Ok(fact) = facts.receive().await {
                        if let ripht::host::HostFact::RequestTraced(request) = fact {
                            let _ = fs::write("app/traced-names", request.trace.names.join(","));
                            break;
                        }
                    }
                });
            }
            #[cfg(unix)]
            terminate.recv().await;
            // A Windows child waits here until `stop` ends it.
            #[cfg(windows)]
            std::future::pending::<()>().await;
            server
                .shutdown(ripht::ShutdownRequest::graceful().build()?)
                .await?;
            Ok(())
        });
    }
    builder.run().map_err(Into::into)
}

fn unused_address() -> io::Result<SocketAddr> {
    TcpListener::bind("127.0.0.1:0")?.local_addr()
}

fn command(dir: &Path, address: SocketAddr, kind: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .current_dir(dir)
        .args([
            "--linked-server",
            &address.to_string(),
            "relative root",
            kind,
        ])
        .env("APP_ENV", "local")
        .env("CALLER_ONLY", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    command
}

struct ServerChild(Child);

impl Drop for ServerChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(dir: &Path, address: SocketAddr, kind: &str) -> io::Result<ServerChild> {
    command(dir, address, kind).spawn().map(ServerChild)
}

/// SIGTERM drains the server, which then exits cleanly.
#[cfg(unix)]
fn stop(child: &mut Child) -> io::Result<()> {
    // SAFETY: `kill` reads only its two integers; the pid is this test's child.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    wait_for_exit(child)
}

/// Ends the server: a Windows server drains only on a console event, which
/// needs a console the test runner may not have.
#[cfg(windows)]
fn stop(child: &mut Child) -> io::Result<()> {
    child.kill()?;
    child.wait().map(drop)
}

#[cfg(unix)]
fn wait_for_exit(child: &mut Child) -> io::Result<()> {
    let deadline = Instant::now() + LIMIT;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "server did not drain",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if child.wait()?.success() {
        return Ok(());
    }
    Err(io::Error::other("server exited with failure"))
}

fn response(address: SocketAddr, child: &mut Child) -> io::Result<String> {
    read_response(request(address, child, "/")?)
}

fn request(address: SocketAddr, child: &mut Child, uri: &str) -> io::Result<TcpStream> {
    let deadline = Instant::now() + LIMIT;
    let mut stream = loop {
        match TcpStream::connect_timeout(&address, Duration::from_millis(200)) {
            Ok(stream) => break stream,
            Err(error) => {
                if Instant::now() >= deadline || child.try_wait()?.is_some() {
                    return Err(error);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(8)))?;
    write!(stream, "GET {uri} HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    Ok(stream)
}

fn read_response(mut stream: TcpStream) -> io::Result<String> {
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    assert!(
        response.starts_with("HTTP/1.0 200 ") || response.starts_with("HTTP/1.1 200 "),
        "{response}"
    );
    Ok(response.split_once("\r\n\r\n").unwrap().1.to_owned())
}
