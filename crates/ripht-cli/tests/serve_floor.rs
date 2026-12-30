//! `ripht serve` and `ripht doctor` with `ripht` itself as the runtime's worker.
//!
//! The PHP build's worker is a copy of the `ripht` binary, so a
//! worker start re-enters `ripht`'s `main` with the worker token and no
//! arguments, and a `ripht_process_run` inside a request re-executes it as a PHP
//! child. The application is Composer-shaped without Composer: a `composer.json`,
//! a `composer.lock`, a hand-written `vendor/autoload.php` whose fake
//! `TestChild\Entry` responds to one init frame, and an executable that
//! stands in for Composer's platform check. The bundle records the PHP release
//! `ripht` links, except where a test records another to see it refused. The
//! floor exists on Linux and macOS only.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::num::NonZeroU64;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{LazyLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use nix::pty::{OpenptyResult, openpty};
use ripht::advanced::build::PHP_SECURITY_FLOOR;
use ripht::execution::PHP_VERSION;
use ripht_php_protocol::{
    WORKER_APPLICATION_STDOUT_FD, WORKER_ENV, WORKER_TOKEN, WorkerInit, WorkerStartupFailed,
    read_versioned_frame, write_versioned_frame,
};
use serde_json::Value;

use support::{
    TempDirectory, exit_within, finish_within, install_current_build, json_report, lines,
    listening_address, output_within, tempdir,
};

/// How long `ripht serve` may take to report its listener, worker start included.
const READY_BOUND: Duration = Duration::from_secs(60);

/// How long one HTTP exchange may take, a child's round trip included.
const REQUEST_BOUND: Duration = Duration::from_secs(20);

/// How long `ripht serve` may take to exit after SIGTERM, or `ripht doctor` to finish.
const EXIT_BOUND: Duration = Duration::from_secs(60);

/// The host's worker startup timeout. A refusal inside it waited out no worker start.
const WORKER_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

const FRAMES: &str = include_str!("fixtures/frames.php");

const FAKE_AUTOLOAD: &str = include_str!("fixtures/children/autoload.php");

const ROUND_TRIP: &str = include_str!("fixtures/children/round_trip.php");

/// The front controller: `?case=round_trip` runs one child's round trip; `?case=child`
/// runs [`CHILD_REPORT`]; otherwise it reports a floor handle of its own and,
/// given `?handle=N`, what writing to a handle id an earlier request held
/// returned.
///
/// The shell call stays in its own file: on-access malware scanners classify a
/// script that gates `shell_exec` on `$_GET` as a web shell and refuse every
/// open of it with `EPERM`.
const FRONT_CONTROLLER: &str = r#"<?php

declare(strict_types=1);

if (($_GET['case'] ?? '') === 'round_trip') {
    require __DIR__ . '/round_trip.php';

    return;
}

if (($_GET['case'] ?? '') === 'child') {
    require __DIR__ . '/child_report.php';

    return;
}

if (($_GET['case'] ?? '') === 'pid') {
    echo getmypid();

    return;
}

if (($_GET['case'] ?? '') === 'hold') {
    $root = dirname(__DIR__);
    touch($root . '/hold-started');
    while (!is_file($root . '/hold-release')) {
        usleep(10000);
        clearstatcache();
    }
    echo getmypid();

    return;
}

if (($_GET['case'] ?? '') === 'ini-strings') {
    echo implode('|', array_map('ini_get', ['user_agent', 'docref_root', 'docref_ext', 'error_prepend_string', 'error_append_string', 'from', 'arg_separator.input']));

    return;
}

if (($_GET['case'] ?? '') === 'sleep') {
    sleep(60);

    return;
}

if (($_GET['case'] ?? '') === 'client') {
    echo $_SERVER['REMOTE_ADDR'], '|', strlen((string) file_get_contents('php://input'));

    return;
}

if (($_GET['case'] ?? '') === 'ini') {
    echo ini_get('memory_limit'), '|', ini_get('max_input_vars');

    return;
}

$previous = isset($_GET['handle']) ? ripht_fd_write((int) $_GET['handle'], 'x') : null;

header('Content-Type: application/json');
echo json_encode(['stream' => ripht_std_stream(1), 'again' => ripht_std_stream(1), 'previous' => $previous]);
"#;

/// Reports the worker markers a request sees and what `ripht --version` printed
/// when the request ran it.
const CHILD_REPORT: &str = r#"<?php

declare(strict_types=1);

$ripht = trim((string) file_get_contents(dirname(__DIR__) . '/ripht-binary'));
$version = shell_exec(escapeshellarg($ripht) . ' --version 2>&1');

header('Content-Type: application/json');
echo json_encode([
    'worker' => getenv('RIPHT_WORKER'),
    'tracing' => getenv('RIPHT_WORKER_FUNCTION_TRACING'),
    'drain' => getenv('RIPHT_WORKER_DRAIN_ON_SIGNAL'),
    'child_entry' => getenv('RIPHT_WORKER_CHILD_ENTRY'),
    'version' => is_string($version) ? trim($version) : null,
]);
"#;

/// The stand-in for `composer check-platform-reqs --format=json`.
const COMPOSER: &str =
    "#!/bin/sh\nprintf '%s' '[{\"name\":\"php\",\"version\":\"8.5.14\",\"status\":\"success\"}]'\n";

/// A Composer that waits for a program it started. `composer-started` holds its PID,
/// which is also its process group.
const WAITING_COMPOSER: &str = "#!/bin/sh\n/bin/sleep 60 &\nprintf '%s' $$ > composer-pid\n/bin/mv composer-pid composer-started\nwait\n";

/// A Composer that passes and leaves a program of its group running, which holds its
/// output. `composer-started` holds the group.
const LEAVING_COMPOSER: &str = "#!/bin/sh\n/bin/sleep 600 &\nprintf '%s' $$ > composer-pid\n/bin/mv composer-pid composer-started\nprintf '[]'\n";

/// Passes, and leaves a process in a session of its own that holds the output until
/// `left` is gone.
const LEAVE_A_SESSION: &str = r#"<?php
if (pcntl_fork() === 0) {
    posix_setsid();
    touch('left');
    while (is_file('left')) {
        usleep(10000);
        clearstatcache();
    }
    posix_kill(getmypid(), SIGKILL);
}
while (!is_file('left')) {
    usleep(1000);
    clearstatcache();
}
echo '[]';
"#;

/// A Composer that passes once `finish-composer` exists.
const HELD_COMPOSER: &str = "#!/bin/sh\n: > composer-started\nwhile [ ! -e finish-composer ]; do /bin/sleep 0.01; done\nprintf '[]'\n";

/// What most tests serve with, made once for all of them: a build whose worker is
/// the whole `ripht` binary, and [`COMPOSER`].
struct Shared {
    directory: TempDirectory,
    store: PathBuf,
    composer: PathBuf,
}

static SHARED: LazyLock<Shared> = LazyLock::new(|| {
    let directory = tempdir().expect("temporary directory");
    let store = directory.path().join("runtime/default");
    let composer = directory.path().join("composer");

    install_worker(&store, Path::new(env!("CARGO_BIN_EXE_ripht")), PHP_VERSION);
    write_composer(&composer, COMPOSER);
    for program in [Path::new(env!("CARGO_BIN_EXE_ripht")), &composer] {
        run_once(program, directory.path());
    }
    // SAFETY: the callback takes no argument and does not unwind.
    let registered = unsafe { libc::atexit(remove_shared) };
    assert_eq!(registered, 0, "atexit accepts the callback");

    Shared {
        directory,
        store,
        composer,
    }
});

/// Nothing drops a static, so the directory goes when the process exits.
extern "C" fn remove_shared() {
    let _ = SHARED.directory.remove();
}

/// Installs a build of `php_version` with a copy of `worker` in `store` and selects it.
fn install_worker(store: &Path, worker: &Path, php_version: &str) {
    install_current_build(store, |build| {
        support::write_bundle_with_worker_binary(build, worker, php_version);
    });
    run_once(&store.join("current/worker"), store);
}

fn write_composer(path: &Path, script: &str) {
    fs::write(path, script).expect("write composer");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make composer executable");
}

/// Runs the new `program` with `--version`.
///
/// macOS assesses a file the first time it is executed, one file at a time across the
/// whole system, and the new process waits at dyld until that finishes. A long
/// assessment queue then slows the fixture instead of spending [`READY_BOUND`] and the
/// worker's startup timeout.
fn run_once(program: &Path, home: &Path) {
    let status = support::isolated_command(program, &home.join(".ripht-test-home"))
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap_or_else(|error| panic!("run {}: {error}", program.display()));

    assert!(
        status.success(),
        "{} --version: {status}",
        program.display()
    );
}

struct Fixture {
    temp: TempDirectory,
    store: PathBuf,
    app: PathBuf,
    composer: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempdir().expect("temporary directory");
        let app = temp.path().join("app");

        fs::create_dir_all(app.join("public")).expect("create public");
        fs::create_dir_all(app.join("vendor")).expect("create vendor");
        fs::write(app.join("composer.json"), "{}").expect("write composer.json");
        fs::write(app.join("composer.lock"), "{}\n").expect("write composer.lock");
        fs::write(app.join("vendor/autoload.php"), FAKE_AUTOLOAD).expect("write autoload");
        fs::write(app.join("frames.php"), FRAMES).expect("write frames.php");
        for (name, script) in [
            ("index.php", FRONT_CONTROLLER),
            ("child_report.php", CHILD_REPORT),
            ("round_trip.php", ROUND_TRIP),
            ("frames.php", FRAMES),
        ] {
            let path = app.join("public").join(name);

            fs::write(&path, script).unwrap_or_else(|error| panic!("write {name}: {error}"));
            // An on-access scanner that refuses a script fails the read here, by
            // name, instead of as a PHP fatal inside a worker.
            fs::read(&path).unwrap_or_else(|error| panic!("read back {name}: {error}"));
        }

        fs::write(app.join("ripht-binary"), env!("CARGO_BIN_EXE_ripht"))
            .expect("write ripht-binary");

        Self {
            temp,
            store: SHARED.store.clone(),
            app,
            composer: SHARED.composer.clone(),
        }
    }

    /// A fixture whose PHP build records `php_version`.
    fn recording(php_version: &str) -> Self {
        Self::with_worker(Path::new(env!("CARGO_BIN_EXE_ripht")), php_version)
    }

    /// A fixture with a build of its own, whose worker is a copy of `worker`.
    fn with_worker(worker: &Path, php_version: &str) -> Self {
        let mut fixture = Self::new();
        fixture.store = fixture.temp.path().join("runtime/default");
        install_worker(&fixture.store, worker, php_version);
        fixture
    }

    /// A fixture whose Composer is `script`.
    fn with_composer(script: &str) -> Self {
        let mut fixture = Self::new();
        fixture.composer = fixture.temp.path().join("composer");
        write_composer(&fixture.composer, script);
        fixture
    }

    /// Writes `fail.php`, which logs a line and then throws, and shows neither.
    fn write_failing_page(&self) {
        fs::write(
            self.app.join("public/fail.php"),
            r#"<?php
ini_set('display_errors', '0');
error_log('looking for paper');
throw new RuntimeException('no paper');
"#,
        )
        .expect("write fail.php");
    }

    /// `ripht <command>` against this fixture's store, Composer, and application.
    fn ripht(&self, command: &str, flags: &[&str]) -> Command {
        let mut ripht = support::ripht_command(self.temp.path());

        ripht
            .arg(command)
            .args(flags)
            .arg("--build-store")
            .arg(&self.store)
            .arg("--composer")
            .arg(&self.composer)
            .arg(&self.app)
            .stdin(Stdio::null());

        ripht
    }
}

/// A `ripht serve` child killed and reaped if the test ends without stopping it.
struct Server {
    child: Child,
    address: String,
    stderr: mpsc::Receiver<String>,
}

impl Server {
    fn start(fixture: &Fixture) -> Self {
        Self::start_with(fixture, &[])
    }

    /// Starts `ripht serve` with `flags` after the log and address flags.
    fn start_with(fixture: &Fixture, flags: &[&str]) -> Self {
        Self::listening(Self::command(fixture, flags))
    }

    fn command(fixture: &Fixture, flags: &[&str]) -> Command {
        let flags = [&["--log-format", "json", "--address", "127.0.0.1:0"], flags].concat();
        fixture.ripht("serve", &flags)
    }

    fn listening(command: Command) -> Self {
        let mut server = Self::spawn(command);
        server.address = listening_address(&server.stderr);
        server
    }

    /// Starts `ripht serve` with the new FIFO `log` as its stderr. The FIFO is
    /// read until the server listens and then only through the returned reader.
    fn start_logging_to(log: &Path, fixture: &Fixture, flags: &[&str]) -> (Self, BufReader<File>) {
        let name = CString::new(log.as_os_str().as_bytes()).expect("FIFO path");
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // Opening one end waits for the other, except for a handle that is both.
        let both = File::options()
            .read(true)
            .write(true)
            .open(log)
            .expect("open the FIFO");
        let stderr = File::options().write(true).open(log).expect("its writer");
        let reader = File::open(log).expect("its reader");
        drop(both);

        let flags = [&["--log-format", "json", "--address", "127.0.0.1:0"], flags].concat();
        let child = fixture
            .ripht("serve", &flags)
            .process_group(0)
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("ripht serve starts");

        Self::listening_through(child, reader)
    }

    /// Starts `ripht serve` in a session of its own on a new pseudo-terminal,
    /// where it also logs. Dropping the returned file closes the terminal.
    fn spawn_on_terminal(fixture: &Fixture, flags: &[&str]) -> (Child, File) {
        let OpenptyResult { master, slave } = openpty(None, None).expect("open a pty");
        // SAFETY: fcntl changes only this descriptor's flags. A copy in the
        // server would keep the terminal open.
        let kept = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(kept, 0);

        let flags = [&["--log-format", "json", "--address", "127.0.0.1:0"], flags].concat();
        let mut serve = fixture.ripht("serve", &flags);
        serve
            .stdin(slave.try_clone().expect("duplicate the terminal"))
            .stdout(Stdio::null())
            .stderr(slave);
        // SAFETY: the closure makes only async-signal-safe system calls, and
        // descriptor 0 is the terminal by then.
        unsafe {
            serve.pre_exec(|| {
                if libc::setsid() == -1
                    || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1
                    || libc::signal(libc::SIGHUP, libc::SIG_DFL) == libc::SIG_ERR
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        (
            serve.spawn().expect("ripht serve starts"),
            File::from(master),
        )
    }

    /// Reads `log` until `child` listens.
    fn listening_through(child: Child, log: File) -> (Self, BufReader<File>) {
        let mut server = Self {
            child,
            address: String::new(),
            stderr: mpsc::channel().1,
        };
        let mut reader = BufReader::new(log);
        let (listening, started) = mpsc::channel();

        thread::spawn(move || {
            let ready = reader
                .by_ref()
                .lines()
                .map_while(Result::ok)
                .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
                .find(|event| event["event"] == "server.ready");
            let _ = listening.send((ready, reader));
        });
        let (ready, reader) = started
            .recv_timeout(READY_BOUND)
            .expect("ripht serve listens");
        server.address = ready
            .as_ref()
            .and_then(|ready| ready["address"].as_str())
            .expect("the address ripht serve listens on")
            .to_owned();

        (server, reader)
    }

    /// Starts `ripht serve` with `flags` as the foreground process group of a
    /// new terminal, as a shell does, and returns the terminal's other end.
    fn start_on_terminal(fixture: &Fixture, flags: &[&str]) -> (Self, File) {
        let OpenptyResult { master, slave } = openpty(None, None).expect("open a pty");
        let mut serve = Self::command(fixture, flags);

        serve
            .stdin(Stdio::from(
                slave.try_clone().expect("duplicate the terminal"),
            ))
            .stdout(Stdio::from(slave));
        // SAFETY: runs in the forked child before exec, where only async-signal-safe
        // calls are allowed. `setsid` and `ioctl` are system calls that allocate
        // nothing and take no lock; fd 0 is already the terminal.
        unsafe {
            serve.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let terminal = File::from(master);
        let mut screen = terminal.try_clone().expect("duplicate the terminal");
        // macOS holds a session leader's exit until its terminal's output is read.
        thread::spawn(move || std::io::copy(&mut screen, &mut std::io::sink()));

        let mut server = Self::follow_log(serve);
        server.address = listening_address(&server.stderr);

        (server, terminal)
    }

    /// Runs `command` in a process group of its own, which `drop` ends.
    fn spawn(mut command: Command) -> Self {
        command.process_group(0).stdout(Stdio::null());

        Self::follow_log(command)
    }

    /// Starts `serve`, which leads its own process group, and follows its log.
    fn follow_log(mut serve: Command) -> Self {
        let mut child = serve
            .stderr(Stdio::piped())
            .spawn()
            .expect("ripht serve starts");
        let stderr = lines(child.stderr.take().expect("stderr pipe"));

        Self {
            child,
            address: String::new(),
            stderr,
        }
    }

    /// The next `name` event of the log.
    fn logged(&self, name: &str) -> Value {
        let deadline = Instant::now() + REQUEST_BOUND;

        loop {
            let line = self
                .stderr
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("ripht serve logged no {name}"));
            let event = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);

            if event["event"] == name {
                return event;
            }
        }
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(&self.address).expect("connect to ripht serve");

        stream
            .set_read_timeout(Some(REQUEST_BOUND))
            .expect("set the read timeout");
        stream
    }

    fn request(&self, path: &str) -> TcpStream {
        let mut stream = self.connect();

        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .expect("send the request");
        stream
    }

    /// Sends `GET path` and returns the status and the raw body.
    fn get(&self, path: &str) -> (u16, Vec<u8>) {
        Self::read_response(self.request(path))
    }

    fn read_response(mut stream: TcpStream) -> (u16, Vec<u8>) {
        let mut reply = Vec::new();

        stream.read_to_end(&mut reply).expect("read the response");

        let split = reply
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap_or_else(|| panic!("no header end: {}", String::from_utf8_lossy(&reply)));
        let head = String::from_utf8_lossy(&reply[..split]).into_owned();
        let status = head
            .get(9..12)
            .and_then(|digits| digits.parse::<u16>().ok())
            .unwrap_or_else(|| panic!("no status line: {head}"));
        let body = reply[split + 4..].to_vec();
        let body = if head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            dechunk(&body)
        } else {
            body
        };

        (status, body)
    }

    /// Sends `GET path`, requires 200, and parses the JSON body.
    fn get_json(&self, path: &str) -> Value {
        let (status, body) = self.get(path);
        let text = String::from_utf8_lossy(&body);

        assert_eq!(status, 200, "GET {path} returned {status}: {text}");

        serde_json::from_slice(&body)
            .unwrap_or_else(|error| panic!("GET {path} is not JSON ({error}): {text}"))
    }

    /// The events about requests and PHP's messages written up to and including
    /// the first finished request.
    fn logged_request(&self) -> Vec<Value> {
        let deadline = Instant::now() + REQUEST_BOUND;
        let mut events = Vec::new();

        loop {
            let line = self
                .stderr
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("ripht serve logged no finished request: {events:?}"));
            let event = serde_json::from_str::<Value>(&line)
                .unwrap_or_else(|_| panic!("ripht serve logged a line that is no event: {line}"));
            let name = event["event"].as_str().unwrap_or_default().to_owned();

            if name.starts_with("request.") || name.starts_with("php.") {
                events.push(event);
            }
            if name == "request.completed" {
                return events;
            }
        }
    }

    fn signal_group(&self, signal: libc::c_int) {
        assert_eq!(self.signal(true, signal), 0);
    }

    fn signal(&self, group: bool, signal: libc::c_int) -> libc::c_int {
        let pid = libc::pid_t::try_from(self.child.id()).expect("pid fits pid_t");
        // SAFETY: the unreaped child leads the isolated process group for this fixture.
        unsafe { libc::kill(if group { -pid } else { pid }, signal) }
    }

    fn wait_for_listener_to_close(&self) {
        let deadline = Instant::now() + EXIT_BOUND;
        let address = self.address.parse().expect("numeric listener address");
        while TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok() {
            assert!(
                Instant::now() < deadline,
                "ripht kept accepting connections"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stops the server with SIGTERM and requires a clean exit; an unclean one
    /// fails with the stderr lines that followed the listener report.
    fn stop(mut self) {
        assert_eq!(self.signal(false, libc::SIGTERM), 0);

        let status = exit_within(&mut self.child, EXIT_BOUND);

        if status.success() {
            return;
        }

        let deadline = Instant::now() + REQUEST_BOUND;
        let mut lines = Vec::new();

        while let Ok(line) = self
            .stderr
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            lines.push(line);
        }

        panic!(
            "ripht serve exited with {status} after SIGTERM; stderr:\n{}",
            lines.join("\n")
        );
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.signal(true, libc::SIGKILL);
            let _ = self.child.wait();
        }
    }
}

fn blocking_front_controller(fixture: &Fixture) -> (PathBuf, PathBuf) {
    fs::write(
        fixture.app.join("public/index.php"),
        r#"<?php
        $root = dirname(__DIR__);
        touch($root . '/request-started');
        $deadline = microtime(true) + 15;
        while (!is_file($root . '/release-request') && microtime(true) < $deadline) {
            usleep(10000);
            clearstatcache();
        }
        echo is_file($root . '/release-request') ? 'request finished' : 'request timed out';
        "#,
    )
    .expect("write front controller");
    (
        fixture.app.join("request-started"),
        fixture.app.join("release-request"),
    )
}

/// A path of a PHP page as long as an access line keeps it.
fn long_path() -> String {
    format!("/{}?case=pid", "p".repeat(4000))
}

fn wait_for_marker(started: &Path) {
    let deadline = Instant::now() + REQUEST_BOUND;
    while !started.is_file() {
        assert!(
            Instant::now() < deadline,
            "missing startup marker {started:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn serve_reaps_the_worker_when_startup_is_interrupted() {
    let scratch = tempdir().expect("worker fixture directory");
    let worker = scratch.path().join("held-worker");
    fs::write(
        &worker,
        r#"#!/bin/sh
if [ "$1" = --version ]; then exit 0; fi
# INT and TERM are left to the host, as a worker does.
trap '' INT TERM
printf '%s\n' "$$" > worker-pid
/bin/mv worker-pid worker-started
exec /bin/sleep 30
"#,
    )
    .expect("write held worker");
    let fixture = Fixture::with_worker(&worker, PHP_VERSION);
    for (group, signal) in [
        (false, libc::SIGINT),
        (false, libc::SIGTERM),
        (true, libc::SIGINT),
        (true, libc::SIGTERM),
    ] {
        let mut server = Server::spawn(Server::command(&fixture, &["--workers", "1"]));
        let started = fixture.app.join("worker-started");
        wait_for_marker(&started);
        let worker_pid = fs::read_to_string(&started)
            .expect("worker pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("valid worker pid");
        assert_eq!(server.signal(group, signal), 0);
        let status = exit_within(&mut server.child, EXIT_BOUND);
        let mut stderr = Vec::new();
        let deadline = Instant::now() + REQUEST_BOUND;
        while let Ok(line) = server
            .stderr
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            stderr.push(line);
        }
        let stderr = stderr.join("\n");
        assert_eq!(status.signal(), Some(signal), "{stderr}");
        assert!(!stderr.contains("server.ready"), "{stderr}");
        // SAFETY: signal zero only checks whether the fixture worker's PID exists.
        assert_eq!(unsafe { libc::kill(worker_pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        fs::remove_file(started).expect("reset worker startup marker");
    }
}

#[test]
fn a_signal_that_ends_ripht_ends_its_composer_check() {
    let fixture = Fixture::with_composer(WAITING_COMPOSER);
    let started = fixture.app.join("composer-started");
    let commands: [(&str, &[&str], &[libc::c_int]); 3] = [
        (
            "serve",
            &["--address", "127.0.0.1:0"],
            &[libc::SIGINT, libc::SIGTERM],
        ),
        ("doctor", &[], &[libc::SIGINT, libc::SIGTERM, libc::SIGHUP]),
        (
            "ext",
            &["check"],
            &[libc::SIGINT, libc::SIGTERM, libc::SIGHUP],
        ),
    ];

    for (command, flags, signals) in commands {
        for &signal in signals {
            let mut ripht = Server::spawn(fixture.ripht(command, flags));
            wait_for_marker(&started);
            let composer = composer_group(&started);

            assert_eq!(ripht.signal(false, signal), 0);

            let status = exit_within(&mut ripht.child, EXIT_BOUND);
            let ended = group_ends(composer);
            assert_eq!(shell_status(status), 128 + signal, "ripht {command}");
            assert!(ended, "Composer outlived ripht {command}");
            fs::remove_file(&started).expect("reset Composer's marker");
        }
    }
}

#[test]
fn a_program_that_composer_leaves_running_ends_with_the_check() {
    let fixture = Fixture::with_composer(LEAVING_COMPOSER);
    let started = fixture.app.join("composer-started");

    for (command, flags) in [
        (
            "serve",
            ["--log-format", "json", "--address", "127.0.0.1:0"].as_slice(),
        ),
        ("doctor", &[]),
        ("ext", &["check"]),
    ] {
        let mut ripht = Server::spawn(fixture.ripht(command, flags));
        wait_for_marker(&started);

        assert!(
            group_ends(composer_group(&started)),
            "ripht {command} left the program running"
        );

        if command == "serve" {
            listening_address(&ripht.stderr);
            ripht.stop();
        } else {
            let status = exit_within(&mut ripht.child, EXIT_BOUND);
            assert!(status.success(), "ripht {command}: {status}");
        }
        fs::remove_file(&started).expect("reset Composer's marker");
    }
}

#[test]
fn a_program_outside_composer_s_group_does_not_hold_up_the_check() {
    let fixture = Fixture::with_composer(&format!(
        "#!/bin/sh\nexec '{}' run composer.php\n",
        env!("CARGO_BIN_EXE_ripht")
    ));
    fs::write(fixture.app.join("composer.php"), LEAVE_A_SESSION).expect("write composer.php");

    let check = output_within(&mut fixture.ripht("ext", &["check"]), EXIT_BOUND);

    assert!(check.status.success(), "{check:?}");
}

/// `nohup` starts a program with SIGHUP ignored, and a shell script starts its
/// background programs with SIGINT ignored.
#[test]
fn a_command_finishes_after_a_signal_it_was_started_to_ignore() {
    let fixture = Fixture::with_composer(HELD_COMPOSER);
    let [started, finish] =
        ["composer-started", "finish-composer"].map(|name| fixture.app.join(name));

    for (command, flags) in [("doctor", [].as_slice()), ("ext", &["check"])] {
        for ignored in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            let mut ripht = Server::spawn(ignoring(ignored, fixture.ripht(command, flags)));
            wait_for_marker(&started);

            assert_eq!(ripht.signal(false, ignored), 0);
            fs::write(&finish, "").expect("release Composer");

            let status = exit_within(&mut ripht.child, EXIT_BOUND);
            assert!(status.success(), "ripht {command}, {ignored}: {status}");
            for file in [&started, &finish] {
                fs::remove_file(file).expect("reset Composer's files");
            }
        }
    }
}

#[test]
fn a_doctor_started_with_sighup_ignored_ends_by_sigterm() {
    let fixture = Fixture::with_composer(WAITING_COMPOSER);
    let started = fixture.app.join("composer-started");
    let mut doctor = Server::spawn(ignoring(libc::SIGHUP, fixture.ripht("doctor", &[])));
    wait_for_marker(&started);

    assert_eq!(doctor.signal(false, libc::SIGTERM), 0);

    let status = exit_within(&mut doctor.child, EXIT_BOUND);
    assert!(group_ends(composer_group(&started)));
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status}");
}

/// `command`, started with `signal` ignored.
fn ignoring(signal: libc::c_int, mut command: Command) -> Command {
    // SAFETY: the closure makes one async-signal-safe system call.
    unsafe {
        command.pre_exec(move || {
            libc::signal(signal, libc::SIG_IGN);
            Ok(())
        });
    }
    command
}

fn composer_group(started: &Path) -> libc::pid_t {
    fs::read_to_string(started)
        .expect("Composer's PID")
        .parse()
        .expect("valid PID")
}

/// The status a shell reports for a program that ended with `status`.
fn shell_status(status: ExitStatus) -> i32 {
    status.signal().map_or_else(
        || status.code().expect("an exit code"),
        |signal| 128 + signal,
    )
}

/// Waits for every process of `group` to end; kills those that do not.
fn group_ends(group: libc::pid_t) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    // SAFETY: a fixture started this group, and signal zero only looks for it.
    while unsafe { libc::kill(-group, 0) } == 0 {
        if Instant::now() >= deadline {
            // SAFETY: as above, and a process of the group still runs, so the
            // group is the fixture's.
            unsafe { libc::kill(-group, libc::SIGKILL) };
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

#[test]
fn ctrl_c_ends_a_doctor_that_waits_for_the_application() {
    let fixture = Fixture::new();
    let (started, _) = blocking_front_controller(&fixture);
    let mut doctor = Server::spawn(fixture.ripht("doctor", &[]));
    wait_for_marker(&started);

    assert_eq!(doctor.signal(false, libc::SIGINT), 0);

    let status = exit_within(&mut doctor.child, EXIT_BOUND);
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status}");
}

/// A worker that waits for `start-worker` in the application's directory before
/// it starts, and says so with `worker-started`.
fn held_worker(directory: &Path) -> PathBuf {
    let worker = directory.join("held-worker");
    fs::write(
        &worker,
        format!(
            r#"#!/bin/sh
if [ "$1" = --version ]; then '{worker}' --version; exit 0; fi
# HUP is left to the host, as a worker does.
trap '' HUP
echo started > worker-started
until [ -e start-worker ]; do /bin/sleep 0.05; done
export RIPHT_SMOKE_RUNTIME_FINGERPRINT=sha256:runtime RIPHT_SMOKE_RUNTIME_PHP_VERSION={PHP_VERSION}
exec '{worker}' --worker
"#,
            worker = env!("CARGO_BIN_EXE_ripht-cli-test-worker")
        ),
    )
    .expect("write worker");
    worker
}

#[test]
fn serve_ends_a_start_when_its_terminal_closes() {
    let scratch = tempdir().expect("worker fixture directory");
    let fixture = Fixture::with_worker(&held_worker(scratch.path()), PHP_VERSION);
    let (child, terminal) = Server::spawn_on_terminal(&fixture, &["--workers", "1"]);
    let mut server = Server {
        child,
        address: String::new(),
        stderr: mpsc::channel().1,
    };
    wait_for_marker(&fixture.app.join("worker-started"));

    drop(terminal);

    let status = exit_within(&mut server.child, EXIT_BOUND);
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status}");
    // The worker script's `sleep` may outlive it for a moment.
    let deadline = Instant::now() + REQUEST_BOUND;
    while server.signal(true, 0) == 0 {
        assert!(Instant::now() < deadline, "a process outlived ripht serve");
        thread::sleep(Duration::from_millis(10));
    }
}

/// A reload asked for while the workers start replaces them once they have:
/// they may have read the old code already.
#[cfg(feature = "test-support")]
#[test]
fn serve_reloads_after_a_start_that_sighup_interrupted() {
    let scratch = tempdir().expect("worker fixture directory");
    let fixture = Fixture::with_worker(&held_worker(scratch.path()), PHP_VERSION);
    let flags = [
        "--log-format",
        "json",
        "--address",
        "127.0.0.1:0",
        "--workers",
        "1",
    ];
    let mut serve = fixture.ripht("serve", &flags);
    serve.env("RIPHT_TEST_EXEC_WORKERS", "1");
    let mut server = Server::spawn(serve);
    wait_for_marker(&fixture.app.join("worker-started"));

    assert_eq!(server.signal(false, libc::SIGHUP), 0);
    thread::sleep(Duration::from_millis(300));
    fs::write(fixture.app.join("start-worker"), "").expect("release the worker");
    server.address = listening_address(&server.stderr);

    assert_eq!(server.logged("server.workers_rolled")["replaced"], 1);
}

/// The warning about the unknown variable comes before the check of the PHP build.
/// A start that finished its check before the signal arrived is repeated.
#[test]
fn a_signal_ends_a_start_during_its_build_check() {
    const STARTS: usize = 5;
    let fixture = Fixture::new();

    let stopped_during_check = (0..STARTS).any(|_| {
        let mut serve = Server::command(&fixture, &["--workers", "1"]);
        serve.env("RIPHT_SERVE_WORKER", "4");
        let mut server = Server::spawn(serve);
        server.logged("server.variable_unknown");

        assert_eq!(server.signal(false, libc::SIGTERM), 0);

        let status = exit_within(&mut server.child, EXIT_BOUND);
        assert_eq!(status.signal(), Some(libc::SIGTERM), "{status}");
        !server
            .stderr
            .iter()
            .any(|line| line.contains("server.build_checked"))
    });

    assert!(stopped_during_check, "every start finished its check first");
}

/// The warning about the unknown variable comes before the check of the PHP build.
#[test]
fn serve_reloads_after_a_sighup_during_its_build_check() {
    let fixture = Fixture::new();
    let mut serve = Server::command(&fixture, &["--workers", "1"]);
    serve.env("RIPHT_SERVE_WORKER", "4");
    let mut server = Server::spawn(serve);
    server.logged("server.variable_unknown");

    assert_eq!(server.signal(false, libc::SIGHUP), 0);
    server.address = listening_address(&server.stderr);

    assert_eq!(server.logged("server.workers_rolled")["replaced"], 1);
}

/// A reload asked for before the workers start follows once they have.
#[test]
fn serve_reloads_after_a_sighup_during_its_composer_check() {
    let fixture = Fixture::with_composer(HELD_COMPOSER);
    let flags = [
        "--log-format",
        "json",
        "--address",
        "127.0.0.1:0",
        "--workers",
        "1",
    ];
    let mut server = Server::spawn(fixture.ripht("serve", &flags));
    wait_for_marker(&fixture.app.join("composer-started"));

    assert_eq!(server.signal(false, libc::SIGHUP), 0);
    thread::sleep(Duration::from_millis(300));
    fs::write(fixture.app.join("finish-composer"), "").expect("release Composer");
    server.address = listening_address(&server.stderr);

    assert_eq!(server.logged("server.workers_rolled")["replaced"], 1);
}

#[test]
fn serve_drains_an_in_flight_request_on_group_signals() {
    let fixture = Fixture::new();
    let (started, release) = blocking_front_controller(&fixture);

    for signal in [libc::SIGINT, libc::SIGTERM] {
        let mut server = Server::start_with(&fixture, &["--workers", "1"]);
        let response = server.request("/");
        wait_for_marker(&started);
        server.signal_group(signal);
        server.wait_for_listener_to_close();
        fs::write(&release, "").expect("release PHP");
        assert_eq!(
            Server::read_response(response),
            (200, b"request finished".to_vec())
        );
        assert!(exit_within(&mut server.child, EXIT_BOUND).success());
        fs::remove_file(&started).expect("reset started marker");
        fs::remove_file(&release).expect("reset release marker");
    }
}

/// The system and the shell each send a SIGHUP, and nothing `ripht serve` logs
/// after its terminal closed arrives anywhere.
#[test]
fn serve_drains_once_when_its_terminal_closes() {
    let fixture = Fixture::new();
    let (started, release) = blocking_front_controller(&fixture);
    let (serve, terminal) = Server::spawn_on_terminal(&fixture, &["--workers", "1"]);
    let (mut server, terminal) = Server::listening_through(serve, terminal);
    let response = server.request("/");
    wait_for_marker(&started);

    drop(terminal);
    server.signal_group(libc::SIGHUP);
    server.wait_for_listener_to_close();
    server.signal_group(libc::SIGHUP);
    thread::sleep(Duration::from_millis(300));
    fs::write(&release, "").expect("release PHP");

    assert_eq!(
        Server::read_response(response),
        (200, b"request finished".to_vec())
    );
    assert!(exit_within(&mut server.child, EXIT_BOUND).success());
    let group = libc::pid_t::try_from(server.child.id()).expect("pid fits pid_t");
    assert!(group_ends(group), "a process outlived ripht serve");
}

/// People press Ctrl-C and close the window right away.
#[test]
fn serve_drains_on_when_its_terminal_closes_after_ctrl_c() {
    let fixture = Fixture::new();
    let (started, release) = blocking_front_controller(&fixture);
    let (serve, terminal) = Server::spawn_on_terminal(&fixture, &["--workers", "1"]);
    let (mut server, terminal) = Server::listening_through(serve, terminal);
    let response = server.request("/");
    wait_for_marker(&started);

    server.signal_group(libc::SIGINT);
    server.wait_for_listener_to_close();
    drop(terminal);
    server.signal_group(libc::SIGHUP);
    thread::sleep(Duration::from_millis(300));
    fs::write(&release, "").expect("release PHP");

    assert_eq!(
        Server::read_response(response),
        (200, b"request finished".to_vec())
    );
    assert!(exit_within(&mut server.child, EXIT_BOUND).success());
}

/// A page that prints what its PHP child wrote and how the child ended. The child
/// passes on what a child of its own writes once the test releases it.
const PAGE_WITH_CHILD: &str = r#"<?php
$run = ripht_process_run();
$response = '';
while (($read = ripht_fd_read($run['handle'], 1024))['ok'] && $read['data'] !== '') {
    $response .= $read['data'];
}
echo $response, '|', json_encode(ripht_process_reap($run['pid']));
"#;

const CHILD_WITH_CHILD: &str = r#"<?php
namespace TestChild;

final class Entry
{
    public static function main(): int
    {
        $root = dirname(__DIR__);
        $page = (int) getenv('RIPHT_CHILD_HANDLE');
        if (@mkdir($root . '/outer')) {
            $run = ripht_process_run();
            while (($read = ripht_fd_read($run['handle'], 1024))['ok'] && $read['data'] !== '') {
                ripht_fd_write($page, $read['data']);
            }
            ripht_fd_write($page, ' and outer');

            return 0;
        }
        touch($root . '/request-started');
        $deadline = microtime(true) + 15;
        while (!is_file($root . '/release-request') && microtime(true) < $deadline) {
            usleep(10000);
            clearstatcache();
        }
        pcntl_sigprocmask(SIG_UNBLOCK, [SIGURG], $blocked);
        ripht_fd_write($page, 'inner ' . json_encode($blocked));

        return 0;
    }
}
"#;

/// Ctrl-C on a terminal, or a SIGTERM to a whole service, reaches the PHP
/// children of a request as well. The request still gets their whole response.
#[test]
fn serve_drains_a_request_that_waits_for_its_children() {
    let fixture = Fixture::new();
    fs::write(fixture.app.join("public/index.php"), PAGE_WITH_CHILD).expect("write the page");
    fs::write(fixture.app.join("vendor/autoload.php"), CHILD_WITH_CHILD).expect("write the child");
    let started = fixture.app.join("request-started");
    let release = fixture.app.join("release-request");

    for stop in ["ctrl-c", "sigterm"] {
        let (mut server, mut terminal) = Server::start_on_terminal(
            &fixture,
            &["--workers", "1", "--child-entry", "TestChild\\Entry::main"],
        );
        let response = server.request("/");
        wait_for_marker(&started);
        match stop {
            "ctrl-c" => terminal.write_all(b"\x03").expect("press Ctrl-C"),
            _ => server.signal_group(libc::SIGTERM),
        }
        server.wait_for_listener_to_close();
        fs::write(&release, "").expect("release the child");

        let (status, body) = Server::read_response(response);
        assert_eq!(
            (status, String::from_utf8_lossy(&body).as_ref()),
            (200, r#"inner [] and outer|{"ok":true,"exit":0}"#),
            "{stop}"
        );
        assert!(
            exit_within(&mut server.child, EXIT_BOUND).success(),
            "{stop}"
        );
        fs::remove_dir(fixture.app.join("outer")).expect("reset the outer child's marker");
        fs::remove_file(&started).expect("reset started marker");
        fs::remove_file(&release).expect("reset release marker");
    }
}

/// The same signals reach a process that the page or its PHP child forked. While
/// the one that forked it runs, the request gets its whole response too.
#[test]
fn serve_drains_a_request_that_waits_for_a_forked_process() {
    const RESPONSE_FROM_A_FORK: &str = r#"
        function response_from_a_fork(): string
        {
            $root = dirname(__DIR__);
            if (($pid = pcntl_fork()) === 0) {
                touch($root . '/request-started');
                $deadline = microtime(true) + 15;
                while (!is_file($root . '/release-request') && microtime(true) < $deadline) {
                    usleep(10000);
                    clearstatcache();
                }
                file_put_contents($root . '/response', 'forked');
                posix_kill(getmypid(), SIGKILL);
            }
            while (pcntl_waitpid($pid, $status) !== $pid);

            return (string) @file_get_contents($root . '/response');
        }
        final class ForkingChild
        {
            public static function main(): int
            {
                ripht_fd_write((int) getenv('RIPHT_CHILD_HANDLE'), response_from_a_fork());

                return 0;
            }
        }"#;

    let fixture = Fixture::new();
    let [started, release, response_file] =
        ["request-started", "release-request", "response"].map(|name| fixture.app.join(name));
    fs::write(
        fixture.app.join("vendor/autoload.php"),
        format!("<?php {RESPONSE_FROM_A_FORK}"),
    )
    .expect("write the child");

    for (forker, page) in [
        ("a page", "echo response_from_a_fork();"),
        (
            "a PHP child",
            "$run = ripht_process_run(); ripht_process_reap($run['pid']);
            echo ripht_fd_read($run['handle'], 1024)['data'];",
        ),
    ] {
        fs::write(
            fixture.app.join("public/index.php"),
            format!("<?php require_once dirname(__DIR__) . '/vendor/autoload.php'; {page}"),
        )
        .expect("write the page");
        let mut server = Server::start_with(
            &fixture,
            &["--workers", "1", "--child-entry", "ForkingChild::main"],
        );
        let response = server.request("/");
        wait_for_marker(&started);
        server.signal_group(libc::SIGTERM);
        server.wait_for_listener_to_close();
        fs::write(&release, "").expect("release the fork");

        let (status, body) = Server::read_response(response);
        assert_eq!(
            (status, String::from_utf8_lossy(&body).as_ref()),
            (200, "forked"),
            "{forker}"
        );
        assert!(
            exit_within(&mut server.child, EXIT_BOUND).success(),
            "{forker}"
        );
        for file in [&started, &release, &response_file] {
            fs::remove_file(file).expect("reset the request's files");
        }
    }
}

/// Forks this process, writes the fork's process id to `forked`, and leaves the
/// fork looping until a signal ends it or a minute is over.
const LEAVE_A_FORK: &str = r#"<?php
function leave_a_fork(): void
{
    if (pcntl_fork() !== 0) {
        return;
    }
    $root = dirname(__DIR__);
    file_put_contents($root . '/forked.new', (string) getmypid());
    rename($root . '/forked.new', $root . '/forked');
    $deadline = microtime(true) + 60;
    while (microtime(true) < $deadline) {
        usleep(10000);
    }
    posix_kill(getmypid(), SIGKILL);
}
"#;

/// A process that a page or a PHP child forked ends with the server, even when
/// the process that forked it has ended before.
#[test]
fn serve_leaves_no_forked_process_behind() {
    let fixture = Fixture::new();
    let forked = fixture.app.join("forked");
    fs::write(
        fixture.app.join("vendor/autoload.php"),
        format!(
            "{LEAVE_A_FORK}
            final class ForkingChild
            {{
                public static function main(): int
                {{
                    leave_a_fork();

                    return 0;
                }}
            }}"
        ),
    )
    .expect("write the child");

    for (forker, page) in [
        (
            "a PHP child",
            "$run = ripht_process_run(); ripht_process_reap($run['pid']);",
        ),
        ("a page", "leave_a_fork();"),
        (
            "a fork of a page",
            "if (($pid = pcntl_fork()) === 0) { leave_a_fork(); posix_kill(getmypid(), SIGKILL); }
            pcntl_waitpid($pid, $status);",
        ),
    ] {
        fs::write(
            fixture.app.join("public/index.php"),
            format!(
                "<?php require_once dirname(__DIR__) . '/vendor/autoload.php'; {page} echo 'left';"
            ),
        )
        .expect("write the page");
        let mut server = Server::start_with(
            &fixture,
            &["--workers", "1", "--child-entry", "ForkingChild::main"],
        );
        assert_eq!(server.get("/"), (200, b"left".to_vec()), "{forker}");
        wait_for_marker(&forked);
        let fork: libc::pid_t = fs::read_to_string(&forked)
            .expect("read the fork's process id")
            .parse()
            .expect("a process id");
        // SAFETY: signal zero only checks whether the process exists.
        let runs = || unsafe { libc::kill(fork, 0) } == 0;
        assert!(runs(), "{forker}: the fork ended before the server");

        server.signal_group(libc::SIGTERM);
        let status = exit_within(&mut server.child, EXIT_BOUND);
        let deadline = Instant::now() + REQUEST_BOUND;
        while runs() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let stayed = runs();
        if stayed {
            // SAFETY: `fork` is the process this test's page left running.
            unsafe { libc::kill(fork, libc::SIGKILL) };
        }

        assert!(status.success(), "{forker}: {status}");
        assert!(!stayed, "{forker} left a process behind");
        fs::remove_file(&forked).expect("reset the fork's process id");
    }
}

/// `nohup` starts a program with SIGHUP ignored.
#[test]
fn programs_php_starts_ignore_sighup_when_ripht_serve_was_started_so() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("public/index.php"),
        "<?php echo shell_exec('kill -HUP $$; echo survived');",
    )
    .expect("write front controller");

    for exec_workers in [false, true] {
        let mut serve = Server::command(&fixture, &[]);
        if exec_workers {
            serve.env("RIPHT_TEST_EXEC_WORKERS", "1");
        }
        let server = Server::listening(ignoring(libc::SIGHUP, serve));

        assert_eq!(server.get("/"), (200, b"survived\n".to_vec()));
        server.stop();
    }
}

/// The kernel gives a signal sent to the worker process to any thread that does
/// not block it, so every worker thread but PHP's must block both stop signals.
#[cfg(target_os = "linux")]
#[test]
fn serve_worker_threads_leave_stop_signals_to_php() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("public/index.php"),
        r#"<?php
        foreach (glob('/proc/self/task/*/status') as $status) {
            $fields = file_get_contents($status);
            preg_match('/^Name:\s*(.+)$/m', $fields, $name);
            preg_match('/^Pid:\s*(\d+)$/m', $fields, $tid);
            preg_match('/^SigBlk:\s*(\w+)$/m', $fields, $blocked);
            if ((int) $tid[1] !== getmypid()) {
                echo "$name[1] $blocked[1]\n";
            }
        }
        "#,
    )
    .expect("write front controller");
    let server = Server::start_with(&fixture, &["--workers", "1"]);
    let (status, body) = server.get("/");
    let body = String::from_utf8_lossy(&body).into_owned();
    let threads: Vec<(&str, u64)> = body
        .lines()
        .map(|line| {
            let (name, blocked) = line.rsplit_once(' ').expect("a name and a mask");

            (name, u64::from_str_radix(blocked, 16).expect("a hex mask"))
        })
        .collect();
    let stops = (1 << (libc::SIGINT - 1)) | (1 << (libc::SIGTERM - 1));
    let accepting: Vec<&str> = threads
        .iter()
        .filter(|(_, blocked)| blocked & stops != stops)
        .map(|(name, _)| *name)
        .collect();

    assert_eq!(status, 200, "{body}");
    for name in ["ripht-worker-in", "ripht-template-"] {
        assert!(
            threads.iter().any(|(thread, _)| *thread == name),
            "no {name} thread: {body}"
        );
    }
    assert!(accepting.is_empty(), "{accepting:?} accept a stop signal");
    server.stop();
}

/// A group SIGTERM reaches the worker as well as the host. While the request
/// blocks SIGTERM, the signal waits for PHP's thread, so PHP's handler runs
/// only once the request unblocks it, and the drain still responds to the request.
#[test]
fn serve_holds_a_sigterm_the_request_blocks_through_a_drain() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("public/index.php"),
        r#"<?php
        $root = dirname(__DIR__);
        $handled = 0;
        pcntl_async_signals(true);
        pcntl_signal(SIGTERM, function () use (&$handled): void {
            $handled++;
        });
        pcntl_sigprocmask(SIG_BLOCK, [SIGTERM]);
        touch($root . '/request-started');
        $deadline = microtime(true) + 15;
        while (!is_file($root . '/release-request') && microtime(true) < $deadline) {
            usleep(10000);
            clearstatcache();
        }
        $early = $handled;
        pcntl_sigprocmask(SIG_UNBLOCK, [SIGTERM]);
        pcntl_signal_dispatch();
        echo "early=$early after=$handled";
        "#,
    )
    .expect("write front controller");
    let mut server = Server::start_with(&fixture, &["--workers", "1"]);
    let response = server.request("/");
    wait_for_marker(&fixture.app.join("request-started"));
    server.signal_group(libc::SIGTERM);
    server.wait_for_listener_to_close();
    fs::write(fixture.app.join("release-request"), "").expect("release PHP");

    let (status, body) = Server::read_response(response);
    assert_eq!(
        (status, String::from_utf8_lossy(&body).as_ref()),
        (200, "early=0 after=1")
    );
    assert!(exit_within(&mut server.child, EXIT_BOUND).success());
}

/// SIGHUP replaces every worker while `ripht serve` keeps serving, and a
/// SIGTERM during a roll still drains, whatever SIGHUP follows it.
#[test]
fn serve_rolls_its_workers_on_sighup_and_drains_on_sigterm_mid_roll() {
    let fixture = Fixture::new();
    let mut server = Server::start_with(&fixture, &["--workers", "2"]);
    let pid = |server: &Server| {
        let (status, body) = server.get("/?case=pid");
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        body
    };
    let old = (0..10).map(|_| pid(&server)).collect::<Vec<_>>();

    assert_eq!(server.signal(false, libc::SIGHUP), 0);
    let deadline = Instant::now() + READY_BOUND;
    let mut fresh = 0;
    while fresh < 10 {
        assert!(Instant::now() < deadline, "SIGHUP replaced no worker");
        fresh = if old.contains(&pid(&server)) {
            0
        } else {
            fresh + 1
        };
    }

    let started = fixture.app.join("hold-started");
    let held = server.request("/?case=hold");
    wait_for_marker(&started);
    // The held request keeps one worker busy, so the other one responds.
    let idle = pid(&server);
    assert_eq!(server.signal(false, libc::SIGHUP), 0);
    let deadline = Instant::now() + READY_BOUND;
    while pid(&server) == idle {
        assert!(Instant::now() < deadline, "SIGHUP began no second roll");
    }
    assert_eq!(server.signal(false, libc::SIGTERM), 0);
    server.wait_for_listener_to_close();
    assert_eq!(server.signal(false, libc::SIGHUP), 0);
    thread::sleep(Duration::from_millis(300));
    fs::write(fixture.app.join("hold-release"), "").expect("release PHP");

    assert_eq!(Server::read_response(held).0, 200);
    assert!(exit_within(&mut server.child, EXIT_BOUND).success());
}

/// The application path is a link to a release. After the link is pointed at
/// another one, SIGHUP moves PHP's script and working directory there.
#[test]
fn serve_moves_to_the_release_its_link_names_on_sighup() {
    let fixture = Fixture::new();
    let temp = fixture.temp.path().canonicalize().expect("temp");
    let releases = ["release-a", "release-b"].map(|name| temp.join(name));
    fs::rename(&fixture.app, &releases[0]).expect("move the application");
    fs::create_dir_all(releases[1].join("public")).expect("create public");
    fs::create_dir_all(releases[1].join("vendor")).expect("create vendor");
    for file in ["composer.json", "composer.lock", "vendor/autoload.php"] {
        fs::copy(releases[0].join(file), releases[1].join(file)).expect("copy to the release");
    }
    for release in &releases {
        fs::write(
            release.join("public/index.php"),
            "<?php echo __DIR__, '|', getcwd();",
        )
        .expect("write index.php");
    }
    let response =
        |release: &Path| format!("{0}|{0}", release.join("public").display()).into_bytes();
    std::os::unix::fs::symlink(&releases[0], &fixture.app).expect("link");
    let server = Server::start(&fixture);
    assert_eq!(server.get("/"), (200, response(&releases[0])));

    let next = temp.join("next");
    std::os::unix::fs::symlink(&releases[1], &next).expect("next link");
    fs::rename(&next, &fixture.app).expect("swap the link");
    assert_eq!(server.signal(false, libc::SIGHUP), 0);

    let deadline = Instant::now() + READY_BOUND;
    while server.get("/") != (200, response(&releases[1])) {
        assert!(Instant::now() < deadline, "SIGHUP kept the earlier release");
    }
    server.stop();
}

#[test]
fn serve_forces_on_a_second_group_signal_and_reports_abandoned_requests() {
    let fixture = Fixture::new();
    let (started, _release) = blocking_front_controller(&fixture);
    let mut server = Server::start_with(&fixture, &["--workers", "1"]);
    let _active = server.request("/");
    wait_for_marker(&started);

    // A refusal proves the pool queue is full while the sole worker is active.
    let queued = (0..65).map(|_| server.request("/")).collect::<Vec<_>>();
    for stream in &queued {
        stream.set_nonblocking(true).expect("poll queued clients");
    }
    let admitted_deadline = Instant::now() + REQUEST_BOUND;
    let mut status_line = [0; 12];
    while !queued.iter().any(|stream| {
        matches!(stream.peek(&mut status_line), Ok(12)) && &status_line[9..] == b"503"
    }) {
        assert!(
            Instant::now() < admitted_deadline,
            "host did not report a full queue"
        );
        thread::sleep(Duration::from_millis(10));
    }

    server.signal_group(libc::SIGINT);
    server.wait_for_listener_to_close();
    server.signal_group(libc::SIGINT);
    let status = exit_within(&mut server.child, EXIT_BOUND);
    assert!(!status.success(), "shutdown abandoned queued requests");
    let log_deadline = Instant::now() + REQUEST_BOUND;
    let mut forced_by_signal = false;
    let error = loop {
        let line = server
            .stderr
            .recv_timeout(log_deadline.saturating_duration_since(Instant::now()))
            .expect("Ripht logs the abandoned requests");
        let event = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);
        if event["event"] == "server.forced_shutdown" && event["reason"] == "second server signal" {
            forced_by_signal = true;
        }
        if event["reason_code"] == "serve_requests_abandoned" {
            break event;
        }
    };
    assert!(
        forced_by_signal,
        "ripht reports the reason for forcing shutdown"
    );
    let count = error["error"]
        .as_str()
        .and_then(|message| message.strip_prefix("Ripht stopped before "))
        .and_then(|message| message.split_once(" queued "))
        .and_then(|(count, _)| count.parse::<usize>().ok());
    assert!(
        count.is_some_and(|count| (1..=64).contains(&count)),
        "{error}"
    );
}

/// The replacement worker never gets ready, and a queued request makes the
/// drain wait for it.
#[cfg(feature = "test-support")]
#[test]
fn serve_ends_a_start_in_progress_on_a_second_signal() {
    let scratch = tempdir().expect("worker fixture directory");
    let worker = scratch.path().join("worker");
    fs::write(
        &worker,
        format!(
            r#"#!/bin/sh
if [ "$1" = --version ]; then '{worker}' --version; exit 0; fi
if [ ! -e first-worker ]; then
    printf '%s\n' "$$" > first-worker
    export RIPHT_SMOKE_RUNTIME_FINGERPRINT=sha256:runtime RIPHT_SMOKE_RUNTIME_PHP_VERSION={PHP_VERSION}
    exec '{worker}' --worker
fi
printf '%s\n' "$$" > worker-pid
/bin/mv worker-pid second-worker
exec /bin/sleep 30
"#,
            worker = env!("CARGO_BIN_EXE_ripht-cli-test-worker")
        ),
    )
    .expect("write worker");
    let fixture = Fixture::with_worker(&worker, PHP_VERSION);
    let worker_pid = |name: &str| {
        fs::read_to_string(fixture.app.join(name))
            .expect("worker pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("valid worker pid")
    };
    let flags = [
        "--log-format",
        "json",
        "--address",
        "127.0.0.1:0",
        "--workers",
        "1",
    ];
    let mut serve = fixture.ripht("serve", &flags);
    serve.env("RIPHT_TEST_EXEC_WORKERS", "1");
    let mut server = Server::listening(serve);
    // SAFETY: the server has not reaped this worker, which it started.
    assert_eq!(
        unsafe { libc::kill(worker_pid("first-worker"), libc::SIGKILL) },
        0
    );
    wait_for_marker(&fixture.app.join("second-worker"));
    let _queued = server.request("/");
    // Served without PHP, and accepted after the queued request.
    fs::write(fixture.app.join("public/cedar.txt"), "cedar").expect("write a file");
    assert_eq!(server.get("/cedar.txt"), (200, b"cedar".to_vec()));

    assert_eq!(server.signal(false, libc::SIGTERM), 0);
    server.wait_for_listener_to_close();
    assert!(
        server.child.try_wait().expect("poll ripht serve").is_none(),
        "the queued request keeps the drain waiting"
    );
    let forced = Instant::now();
    assert_eq!(server.signal(false, libc::SIGTERM), 0);
    exit_within(&mut server.child, EXIT_BOUND);

    assert!(
        forced.elapsed() < WORKER_STARTUP_TIMEOUT / 3,
        "ripht serve waited {:?} for the start",
        forced.elapsed()
    );
    // SAFETY: signal zero only checks whether the fixture worker's PID exists.
    assert_eq!(unsafe { libc::kill(worker_pid("second-worker"), 0) }, -1);
}

#[test]
fn serve_replaces_a_worker_after_500_requests() {
    let fixture = Fixture::new();
    let server = Server::start_with(&fixture, &["--workers", "1"]);

    let workers = (0..501)
        .map(|_| server.get("/?case=pid"))
        .collect::<Vec<_>>();

    assert_eq!(workers[0].0, 200);
    assert!(workers[..500].iter().all(|worker| *worker == workers[0]));
    assert_ne!(workers[500], workers[0]);
    server.stop();
}

/// A supported PHP release other than the one `ripht` links.
fn another_php() -> &'static str {
    PHP_SECURITY_FLOOR
        .iter()
        .map(|(_, release)| *release)
        .find(|release| *release != PHP_VERSION)
        .expect("the security floor names more than one release")
}

fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::new();

    loop {
        let line_end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("chunk size line");
        let size = usize::from_str_radix(
            std::str::from_utf8(&body[..line_end])
                .expect("chunk size is ASCII")
                .trim(),
            16,
        )
        .expect("chunk size is hexadecimal");

        body = &body[line_end + 2..];

        if size == 0 {
            return decoded;
        }

        decoded.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

#[test]
fn serve_runs_an_unpacked_bundle_after_the_source_is_removed() {
    let mut fixture = Fixture::new();
    let archive = fixture.temp.path().join("app.tar");
    let cache = fixture.temp.path().join("applications");

    fs::create_dir(fixture.app.join("web")).expect("create bundle document root");
    fs::write(
        fixture.app.join("web/start.php"),
        "<?php echo 'Application ready';",
    )
    .expect("write bundle entrypoint");

    let built = support::ripht_command(fixture.temp.path())
        .args(["app", "pack"])
        .arg(&fixture.app)
        .args(["--entrypoint", "web/start.php", "--output"])
        .arg(&archive)
        .output()
        .expect("build application bundle");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    fs::remove_dir_all(&fixture.app).expect("remove application source");

    let unpacked = support::ripht_command(fixture.temp.path())
        .args(["app", "unpack"])
        .arg(&archive)
        .arg("--cache")
        .arg(&cache)
        .output()
        .expect("unpack application bundle");
    assert!(
        unpacked.status.success(),
        "{}",
        String::from_utf8_lossy(&unpacked.stderr)
    );

    let report = String::from_utf8(unpacked.stdout).expect("UTF-8 unpack report");
    let mut lines = report.lines();
    fixture.app = PathBuf::from(lines.next().unwrap().strip_prefix("root: ").unwrap());
    let entrypoint = Path::new(lines.next().unwrap().strip_prefix("entrypoint: ").unwrap());
    let document_root = entrypoint.parent().unwrap().to_str().unwrap();
    let entry_script = entrypoint.to_str().unwrap();

    let server = Server::start_with(
        &fixture,
        &[
            "--public",
            document_root,
            "--front-controller",
            entry_script,
        ],
    );
    assert_eq!(server.get("/"), (200, b"Application ready".to_vec()));
    server.stop();
}

/// Each startup step logs one line, in order, so a stalled start shows which
/// step it is in.
#[test]
fn serve_logs_each_startup_step_in_order() {
    let fixture = Fixture::new();
    let mut server = Server::spawn(Server::command(
        &fixture,
        &["--workers", "2", "--log-level", "info"],
    ));
    let deadline = Instant::now() + READY_BOUND;
    let mut steps = Vec::new();

    while steps
        .last()
        .is_none_or(|step: &Value| step["event"] != "server.ready")
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let line = server
            .stderr
            .recv_timeout(remaining)
            .unwrap_or_else(|_| panic!("ripht serve reported no listener; steps: {steps:?}"));
        let event = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);
        if event["event"]
            .as_str()
            .is_some_and(|name| name.starts_with("server.") || name.starts_with("worker."))
        {
            steps.push(event);
        }
    }
    server.address = steps.last().unwrap()["address"]
        .as_str()
        .unwrap()
        .to_owned();

    let names = steps
        .iter()
        .map(|step| step["event"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "server.build_checked",
            "server.composer_checked",
            "server.starting",
            "worker.commands_checked",
            "worker.template_ready",
            "worker.ready",
            "worker.ready",
            "server.ready",
        ],
        "{steps:?}"
    );
    assert_eq!(steps[0]["php_version"], PHP_VERSION);
    assert_eq!(steps[1]["status"], "passed");
    assert_eq!(steps[3]["workers"], 2);
    assert_eq!(steps[4]["epoch"], 0);

    let elapsed = steps
        .iter()
        .filter(|step| step["event"].as_str().unwrap().starts_with("server."))
        .map(|step| step["duration_ms"].as_u64().expect("duration_ms"))
        .collect::<Vec<_>>();
    assert!(elapsed.is_sorted(), "{elapsed:?}");
    for step in &steps[3..7] {
        assert!(step["duration_ms"].is_u64(), "{step}");
    }

    let workers = &steps[5..7];
    let slots = workers
        .iter()
        .map(|worker| worker["slot_id"].as_u64().unwrap())
        .collect::<Vec<_>>();
    let pids = workers
        .iter()
        .map(|worker| worker["pid"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(slots, [0, 1]);
    let template = steps[4]["pid"].as_u64().expect("template pid");
    assert!(pids[0] > 0 && pids[1] > 0 && pids[0] != pids[1], "{pids:?}");
    assert!(
        template > 0 && !pids.contains(&template),
        "{template} {pids:?}"
    );

    server.stop();
}

/// A request's floor native responds through a `ripht` worker, a repeated std
/// stream ask returns the request's one handle, the handle it opened is closed
/// before the next request, which is handed a fresh one, and a request's
/// `ripht_process_run` boots its child from the application's Composer autoload
/// with the worker's fingerprint secret.
#[test]
fn serve_runs_floor_natives_in_a_ripht_worker() {
    let fixture = Fixture::new();
    let server = Server::start_with(&fixture, &["--child-entry", "TestChild\\Entry::main"]);

    let first = server.get_json("/");

    assert_eq!(
        first["stream"]["ok"], true,
        "ripht_std_stream refused: {first}"
    );
    assert!(first["previous"].is_null(), "first request: {first}");
    assert_eq!(
        first["again"], first["stream"],
        "a repeated ask in one request returns its one handle: {first}"
    );

    let handle = first["stream"]["handle"]
        .as_u64()
        .unwrap_or_else(|| panic!("no handle id: {first}"));
    let second = server.get_json(&format!("/?handle={handle}"));

    assert_eq!(
        second["previous"]["reason"], "unknown_handle",
        "handle {handle} survived into the next request: {second}"
    );
    assert_eq!(second["stream"]["ok"], true, "second request: {second}");
    assert_ne!(
        second["stream"]["handle"], first["stream"]["handle"],
        "the next request is handed a fresh handle, never the closed id: {second}"
    );

    let round_trip = server.get_json("/?case=round_trip");

    assert_eq!(round_trip["run"]["ok"], true, "child refused: {round_trip}");
    assert_eq!(round_trip["child_exit"], 0, "child failed: {round_trip}");
    assert_eq!(
        round_trip["reply"]["verify"]["ok"], true,
        "the child could not verify the parent's fingerprint: {round_trip}"
    );

    server.stop();
}

/// A page starts a PHP child after `fastcgi_finish_request()`. Its client
/// leaves during the download, and the child still runs to its end.
#[test]
fn serve_lets_a_child_finish_after_the_client_left_the_download() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("public/index.php"),
        r#"<?php
        $root = dirname(__DIR__);
        echo str_repeat('x', 16 << 20);
        fastcgi_finish_request();
        $run = ripht_process_run();
        touch($root . '/child-started');
        while (!is_file($root . '/client-left')) {
            usleep(1000);
            clearstatcache();
        }
        $frame = json_encode(['body' => 'b', 'fp' => ripht_fingerprint_mint('b')['fp']]);
        $sent = ripht_fd_write($run['handle'], pack('N', strlen($frame)) . $frame);
        pcntl_waitpid($run['pid'], $status);
        file_put_contents($root . '/end', json_encode([$sent['ok'], pcntl_wifexited($status), pcntl_wexitstatus($status)]));
        rename($root . '/end', $root . '/child-ended');
        "#,
    )
    .expect("write index.php");
    let server = Server::start_with(&fixture, &["--child-entry", "TestChild\\Entry::main"]);

    let mut client = server.request("/");
    client.read_exact(&mut [0; 512]).expect("part of the page");
    wait_for_marker(&fixture.app.join("child-started"));
    drop(client);
    // The host sees the close before the page goes on.
    thread::sleep(Duration::from_millis(100));
    fs::write(fixture.app.join("client-left"), "").expect("let the page go on");

    let ended = fixture.app.join("child-ended");
    wait_for_marker(&ended);
    assert_eq!(
        fs::read_to_string(&ended).expect("child report"),
        "[true,true,0]"
    );
    let events = server.logged_request();
    let [completed] = &events[..] else {
        panic!("expected one request: {events:?}");
    };
    assert_eq!(completed["status"], 200, "{completed}");
    assert_eq!(completed["outcome"], "client_closed", "{completed}");

    server.stop();
}

/// A process a request spawns inherits no worker marker, the tracing marker
/// included: `ripht --version` run from PHP prints the version instead of
/// waiting for an init frame.
#[test]
fn serve_request_children_are_not_workers() {
    let home = tempdir().expect("temporary home");
    let expected = support::isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .expect("ripht --version runs");

    assert!(expected.status.success(), "ripht --version failed");

    let expected = String::from_utf8(expected.stdout).expect("version is UTF-8");
    let fixture = Fixture::new();
    let server = Server::start_with(&fixture, &["--trace", "strlen"]);
    let child = server.get_json("/?case=child");

    assert_eq!(
        child["worker"], false,
        "the worker marker reached the request: {child}"
    );
    assert_eq!(
        child["drain"], false,
        "PHP sees the worker drain marker: {child}"
    );
    assert_eq!(
        child["tracing"], false,
        "the tracing marker reached the request: {child}"
    );
    assert_eq!(
        child["version"],
        expected.trim(),
        "a request's ripht child did not print its version: {child}"
    );

    server.stop();
}

/// A traced request logs its call tree, then the request itself without its
/// query string, both under one request id.
#[test]
fn serve_logs_a_request_after_its_call_tree() {
    let fixture = Fixture::new();
    let server = Server::start_with(&fixture, &["--trace", "json_encode"]);
    server.get_json("/?token=secret");

    let events = server.logged_request();
    let [traced, completed] = &events[..] else {
        panic!("expected a call tree and a request: {events:?}");
    };

    assert_eq!(traced["target"], "ripht::trace");
    assert_eq!(traced["calls"], 1, "{traced}");
    assert!(
        traced["tree"]
            .as_str()
            .expect("tree")
            .contains("json_encode "),
        "{traced}"
    );
    assert_eq!(completed["target"], "ripht::access");
    assert_eq!(completed["request_id"], traced["request_id"]);
    assert_eq!(completed["method"], "GET");
    assert_eq!(completed["path"], "/");
    assert_eq!(completed["status"], 200);
    assert!(!completed.to_string().contains("secret"), "{completed}");

    server.stop();
}

/// A page that fails without a word to its visitor names the reason in the log.
#[test]
fn serve_logs_what_php_reports() {
    let fixture = Fixture::new();
    fixture.write_failing_page();
    let server = Server::start(&fixture);
    assert_eq!(server.get("/fail.php?token=secret"), (500, Vec::new()));

    let events = server.logged_request();
    let [noted, failed, completed] = &events[..] else {
        panic!("expected two messages and a request: {events:?}");
    };

    for (event, level) in [(noted, "INFO"), (failed, "ERROR")] {
        assert_eq!(event["target"], "ripht::php");
        assert_eq!(event["event"], "php.message");
        assert_eq!(event["level"], level, "{event}");
        assert_eq!(event["request_id"], completed["request_id"]);
        assert_eq!(event["path"], "/fail.php");
    }
    assert_eq!(noted["message"], "looking for paper");
    let reason = failed["message"].as_str().expect("message");
    assert!(
        reason.contains("Uncaught RuntimeException: no paper in ")
            && reason.contains("/public/fail.php:")
            && reason.contains("\nStack trace:\n#0 {main}\n"),
        "{reason}"
    );

    server.stop();
}

/// The log says why a page failed after its client left, also when it goes on
/// after `fastcgi_finish_request()`.
#[test]
fn serve_logs_what_php_reports_after_the_client_left() {
    let fixture = Fixture::new();
    let started = fixture.app.join("late-started");
    let release = fixture.app.join("late-release");
    fs::write(
        fixture.app.join("public/late.php"),
        r#"<?php
$root = dirname(__DIR__);
touch($root . '/late-started');
while (!is_file($root . '/late-release')) {
    usleep(1_000);
    clearstatcache();
}
if (isset($_GET['finish'])) {
    fastcgi_finish_request();
}
json_encode([]);
throw new RuntimeException('no paper');
"#,
    )
    .expect("write late.php");
    let server = Server::start_with(&fixture, &["--trace", "json_encode"]);

    for path in ["/late.php", "/late.php?finish"] {
        let client = server.request(path);
        wait_for_marker(&started);
        drop(client);
        thread::sleep(Duration::from_millis(200));
        fs::write(&release, "").expect("release the page");

        let events = server.logged_request();
        let [failed, traced, completed] = &events[..] else {
            panic!("expected a message, a call tree and a request: {events:?}");
        };

        for (event, target) in [(failed, "ripht::php"), (traced, "ripht::trace")] {
            assert_eq!(event["target"], target);
            assert_eq!(event["request_id"], completed["request_id"]);
        }
        assert_eq!(failed["path"], "/late.php");
        assert!(
            failed["message"]
                .as_str()
                .is_some_and(|message| message.contains("Uncaught RuntimeException: no paper")),
            "{failed}"
        );
        assert_eq!(completed["status"], 499);
        assert_eq!(completed["outcome"], "client_closed");

        fs::remove_file(&started).expect("remove the marker");
        fs::remove_file(&release).expect("remove the release");
    }

    server.stop();
}

#[test]
fn serve_hides_php_messages_when_asked() {
    let fixture = Fixture::new();
    fixture.write_failing_page();
    let server = Server::start_with(&fixture, &["--log-level", "info,ripht::php=off"]);
    assert_eq!(server.get("/fail.php").0, 500);

    let events = server.logged_request();
    assert_eq!(events.len(), 1, "{events:?}");

    server.stop();
}

/// The log holds the first and the last messages of a page that never stops
/// logging, and says how many are missing.
#[test]
fn serve_limits_the_messages_of_one_request() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("public/loop.php"),
        "<?php for ($i = 1; $i <= 5_000; $i++) { error_log(\"{$i} \" . str_repeat('x', 1_000)); }
error_log(str_repeat('é', 100_000)); echo 'done';",
    )
    .expect("write loop.php");
    let server = Server::start(&fixture);
    assert_eq!(server.get("/loop.php"), (200, b"done".to_vec()));

    let events = server.logged_request();
    let [messages @ .., left_out, _completed] = &events[..] else {
        panic!("{events:?}");
    };
    let text = |index: usize| messages[index]["message"].as_str().expect("message");

    assert_eq!(messages.len(), 1_000);
    assert!(text(499).starts_with("500 x"));
    assert!(text(500).starts_with("4502 x"));
    assert!(text(999).len() <= 16 * 1024 && text(999).ends_with("é…"));
    assert_eq!(left_out["event"], "php.messages_left_out");
    assert_eq!(left_out["level"], "WARN");
    assert_eq!(left_out["left_out"], 4_001);

    server.stop();
}

/// With a stderr nobody reads, every page responds and a crashed worker is
/// replaced. Once the log is read again it says how many lines are missing.
#[test]
fn serve_responds_while_nobody_reads_its_log() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("public/crash.php"),
        "<?php posix_kill(getmypid(), SIGKILL);",
    )
    .expect("write crash.php");
    let fifo = fixture.temp.path().join("log");
    let (mut server, log) = Server::start_logging_to(&fifo, &fixture, &["--workers", "1"]);
    // An access line holds the path twice: these pages fill the pipe and the
    // 4 MiB that wait for it.
    let path = long_path();
    let pages = 700;

    for page in 0..pages {
        assert_eq!(server.get(&path).0, 200, "page {page}");

        if page == pages / 2 {
            assert_eq!(server.get("/crash.php").0, 502);
        }
    }

    server.stderr = lines(log);
    let lost = server.logged("server.log_lines_lost");
    assert_eq!(lost["level"], "WARN", "{lost}");
    assert!(
        (1..pages).contains(&lost["lines"].as_u64().expect("count")),
        "{lost}"
    );
    assert_eq!(server.get("/after?case=pid").0, 200);
    while server.logged("request.completed")["path"] != "/after" {}

    server.stop();
}

/// SIGTERM ends a server whose stderr is full and unread.
#[test]
fn serve_stops_while_nobody_reads_its_log() {
    let fixture = Fixture::new();
    let fifo = fixture.temp.path().join("log");
    let (mut server, _log) = Server::start_logging_to(&fifo, &fixture, &["--workers", "1"]);
    let path = long_path();

    for page in 0..30 {
        assert_eq!(server.get(&path).0, 200, "page {page}");
    }

    assert_eq!(server.signal(false, libc::SIGTERM), 0);
    assert!(exit_within(&mut server.child, EXIT_BOUND).success());
}

/// `ripht serve` logs to a new reader of its stderr after the first one left,
/// and says how many lines nobody got.
#[test]
fn serve_logs_again_once_its_log_has_a_reader() {
    let fixture = Fixture::new();
    let fifo = fixture.temp.path().join("log");
    let (mut server, log) = Server::start_logging_to(&fifo, &fixture, &[]);

    drop(log);
    for _ in 0..3 {
        assert_eq!(server.get("/unread?case=pid").0, 200);
    }
    // An access line follows its response.
    thread::sleep(Duration::from_millis(100));
    server.stderr = lines(File::open(&fifo).expect("a new reader"));
    assert_eq!(server.get("/read?case=pid").0, 200);
    let lost = server.logged("server.log_lines_lost");
    assert!(lost["lines"].as_u64().expect("count") >= 1, "{lost}");
    assert_eq!(server.get("/after?case=pid").0, 200);
    while server.logged("request.completed")["path"] != "/after" {}

    server.stop();
}

/// A request that finishes after SIGTERM is logged before `ripht serve` exits.
#[test]
fn serve_logs_a_request_that_finishes_during_shutdown() {
    let fixture = Fixture::new();
    let (started, release) = blocking_front_controller(&fixture);
    let mut server = Server::start_with(&fixture, &["--workers", "1"]);
    let held = server.request("/");
    wait_for_marker(&started);

    assert_eq!(server.signal(false, libc::SIGTERM), 0);
    server.wait_for_listener_to_close();
    fs::write(release, "").expect("release PHP");

    assert_eq!(Server::read_response(held).0, 200);
    assert!(exit_within(&mut server.child, EXIT_BOUND).success());

    let events = server.logged_request();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["status"], 200);
}

/// The application's `[php.ini]` reaches the worker's engine, and a `-d` on the
/// command line wins over it.
#[test]
fn serve_starts_workers_with_php_ini_and_defines_win() {
    let fixture = Fixture::new();

    fs::write(
        fixture.app.join("ripht.toml"),
        "[php.ini]\nmemory_limit = \"64M\"\nmax_input_vars = \"3000\"\n",
    )
    .expect("write ripht.toml");

    let server = Server::start(&fixture);
    assert_eq!(server.get("/?case=ini"), (200, b"64M|3000".to_vec()));
    server.stop();

    let server = Server::start_with(&fixture, &["--dev", "-d", "memory_limit=96M"]);
    assert_eq!(server.get("/?case=ini"), (200, b"96M|3000".to_vec()));
    server.stop();
}

/// A worker that cannot start with an INI entry ends `ripht serve`, which names
/// the entry and where it was set.
#[test]
fn serve_refuses_an_ini_entry_php_does_not_know_or_cannot_read() {
    let fixture = Fixture::new();
    let refused = |flags: &[&str], error: &str| {
        let output = output_within(
            fixture
                .ripht(
                    "serve",
                    &["--log-format", "json", "--address", "127.0.0.1:0"],
                )
                .args(flags),
            EXIT_BOUND,
        );
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success(), "{flags:?}: {stderr}");
        assert!(stderr.contains(error), "{flags:?}: {stderr}");
    };

    refused(
        &["-d", "memory_limt=1G"],
        r#"PHP does not know the INI directive \"memory_limt\" from command line"#,
    );
    for define in [
        "user_agent=a~1",
        "user_agent=a(1)",
        "user_agent=\"open",
        "user_agent=${",
    ] {
        refused(
            &["-d", define, "-d", "memory_limit=96M"],
            r#"PHP cannot read the value of the INI directive \"user_agent\" from command line"#,
        );
    }

    fs::write(
        fixture.app.join("ripht.toml"),
        "[php.ini]\nuser_agent = '/logs/a~1'\nmemory_limit = \"64M\"\nmax_input_vars = \"3000\"\n",
    )
    .expect("write ripht.toml");
    refused(
        &[],
        r#"PHP cannot read the value of the INI directive \"user_agent\" from ripht.toml line 2"#,
    );

    let server = Server::start_with(&fixture, &["-d", "user_agent='/logs/a~1'"]);
    assert_eq!(server.get("/?case=ini"), (200, b"64M|3000".to_vec()));
    server.stop();
}

/// php-src gives `cli` other standard streams and another OPcache switch.
#[test]
fn serve_runs_php_as_the_embed_sapi() {
    let fixture = Fixture::new();
    fs::write(fixture.app.join("public/index.php"), "<?php echo PHP_SAPI;")
        .expect("write index.php");

    let server = Server::start(&fixture);
    assert_eq!(server.get("/"), (200, b"embed".to_vec()));
    server.stop();
}

/// PHP reads `extension` and `zend_extension` as it starts and registers neither
/// as a setting.
#[test]
fn serve_loads_the_extensions_its_settings_name() {
    let fixture = Fixture::new();
    let shared = support::compile_extension("ripht_dl_probe", fixture.temp.path());
    let zend = support::compile_extension("ripht_zend_probe", fixture.temp.path());
    fs::write(
        fixture.app.join("ripht.toml"),
        format!("[php.ini]\nextension = \"{}\"\n", shared.display()),
    )
    .expect("write ripht.toml");
    fs::write(
        fixture.app.join("public/index.php"),
        "<?php echo json_encode([ripht_dl_probe(), in_array('Ripht Zend Probe', get_loaded_extensions(true), true)]);",
    )
    .expect("write index.php");

    let server = Server::start_with(
        &fixture,
        &["-d", &format!("zend_extension={}", zend.display())],
    );
    assert_eq!(server.get("/"), (200, b"[true,true]".to_vec()));
    server.stop();
}

/// An extension PHP cannot load leaves the server running, and PHP's reason is in
/// the log.
#[test]
fn serve_logs_why_php_does_not_load_an_extension() {
    let fixture = Fixture::new();
    let missing = fixture.temp.path().join("missing.so");
    let missing = missing.display();
    let other = support::compile_extension("ripht_other_php_probe", fixture.temp.path());

    for (define, reason) in [
        (
            format!("extension={missing}"),
            format!("PHP Warning:  PHP Startup: Unable to load dynamic library '{missing}'"),
        ),
        (
            format!("zend_extension={missing}"),
            format!("Failed loading {missing}:"),
        ),
        (
            format!("extension={}", other.display()),
            "PHP Warning:  PHP Startup: ripht_other_php_probe: Unable to initialize module\nModule compiled with module API=20230831\n".to_owned(),
        ),
    ] {
        let server = Server::spawn(Server::command(&fixture, &["-d", &define]));
        let deadline = Instant::now() + READY_BOUND;
        let mut log = String::new();
        while !log.contains("\"server.ready\"") {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = server
                .stderr
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("ripht serve does not listen: {log}"));
            log += &line;
            log.push('\n');
        }

        assert!(log.contains(&reason), "{define}: {log}");
        server.stop();
    }
}

/// `php -d` puts a value in quotes unless it starts with a letter, a digit or a
/// quote, and `[php.ini]` takes each value as `php.ini` does.
#[test]
fn serve_reads_a_define_as_php_does() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("ripht.toml"),
        "[php.ini]\nuser_agent = \"/toml/a;b\"\nfrom = \"/toml/a;b\"\n",
    )
    .expect("write ripht.toml");

    let server = Server::start_with(
        &fixture,
        &[
            "-d",
            "user_agent=/logs/a~1",
            "-d",
            "docref_root=/logs/a(1)",
            "-d",
            "docref_ext=/logs/a;b",
            "-d",
            "error_prepend_string=^/usr/x",
            "-d",
            "error_append_string='/logs/a~1'",
            "--define",
            "arg_separator.input",
        ],
    );
    assert_eq!(
        server.get("/?case=ini-strings"),
        (
            200,
            b"/logs/a~1|/logs/a(1)|/logs/a;b|^/usr/x|/logs/a~1|/toml/a|1".to_vec()
        )
    );
    server.stop();
}

/// An application with a Composer autoload has workers whose PHP starts children
/// through `ripht_process_run`, and those are handed the INI entries: entries
/// too long for that are refused before any worker starts, by `ripht serve`
/// and by `ripht doctor`.
#[test]
fn serve_and_doctor_refuse_php_ini_too_long_for_a_php_child() {
    let fixture = Fixture::new();

    fs::write(
        fixture.app.join("ripht.toml"),
        format!(
            "[php.ini]\nerror_prepend_string = \"{}\"\n",
            "x".repeat(2100)
        ),
    )
    .expect("write ripht.toml");

    for (command, flags) in [
        (
            "serve",
            vec![
                "--log-format",
                "json",
                "--address",
                "127.0.0.1:0",
                "--child-entry",
                "TestChild\\Entry::main",
            ],
        ),
        (
            "doctor",
            vec!["--json", "--child-entry", "TestChild\\Entry::main"],
        ),
    ] {
        let started = Instant::now();
        let output = output_within(&mut fixture.ripht(command, &flags), EXIT_BOUND);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert!(!output.status.success(), "{command}: {text}");
        assert!(
            text.contains(
                "The [php.ini] entries are too long for PHP children: \
                 they must fit in 2,048 bytes with Ripht's own settings."
            ),
            "{command}: {text}"
        );
        assert!(
            text.contains("\"serve_php_ini_too_long\""),
            "{command}: {text}"
        );
        assert!(
            started.elapsed() < WORKER_STARTUP_TIMEOUT,
            "{command} waited out a worker start"
        );
    }
}

/// `ripht doctor` starts the same `ripht` worker and its application probe passes.
#[test]
fn doctor_probes_a_ripht_worker() {
    let fixture = Fixture::new();
    let output = output_within(&mut fixture.ripht("doctor", &["--json"]), EXIT_BOUND);

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let report = json_report(&output, "doctor", true);

    assert_eq!(report["data"]["worker_startup"], "ok");
    assert_eq!(report["data"]["application_probe"]["outcome"], "ok");
    assert_eq!(report["data"]["application_probe"]["status"], 200);
}

/// What the application and the processes it starts write to standard output is no
/// part of the report.
#[test]
fn doctor_json_prints_only_the_report_on_stdout() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("vendor/autoload.php"),
        "<?php class Report { static function send(): int { echo \"from a PHP child\\n\"; return 0; } }",
    )
    .expect("write autoload");
    fs::write(
        fixture.app.join("public/index.php"),
        r#"<?php
file_put_contents('php://stdout', "from the application\n");
proc_close(proc_open('echo from a program', [], $pipes));
pcntl_waitpid(ripht_process_run()['pid'], $status);
if (($child = pcntl_fork()) === 0) {
    file_put_contents('php://stdout', "from a forked child\n");
    posix_kill(getmypid(), SIGKILL);
}
pcntl_waitpid($child, $status);
echo 'ok';
"#,
    )
    .expect("write index.php");

    let output = output_within(
        &mut fixture.ripht("doctor", &["--json", "--child-entry", "Report::send"]),
        EXIT_BOUND,
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        serde_json::from_slice::<Value>(&output.stdout).is_ok(),
        "{stdout}"
    );
    for writer in [
        "the application",
        "a program",
        "a PHP child",
        "a forked child",
    ] {
        assert!(stderr.contains(&format!("from {writer}\n")), "{stderr}");
    }
}

/// A flag wins over a variable, and a variable over `ripht.toml`.
#[test]
fn serve_applies_its_limits_and_trusted_proxies() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("ripht.toml"),
        "[serve]\nconnection_idle_timeout = '1s'\nmax_connections = 5\nrequest_body_limit = '1'\n",
    )
    .expect("write ripht.toml");
    let mut command = Server::command(
        &fixture,
        &[
            "--request-body-limit",
            "1K",
            "--trusted-proxy",
            "127.0.0.1",
            "--trusted-proxy-header",
            "X-Forwarded-For",
        ],
    );
    command
        .env("RIPHT_SERVE_MAX_CONNECTIONS", "1")
        .env("RIPHT_SERVE_REQUEST_BODY_LIMIT", "2");
    let server = Server::listening(command);
    let post = |length: usize| {
        let mut stream = server.connect();
        write!(
            stream,
            "POST /?case=client HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             X-Forwarded-For: 203.0.113.9\r\nContent-Length: {length}\r\n\r\n{}",
            "x".repeat(length)
        )
        .expect("send the request");
        stream
    };

    assert_eq!(
        Server::read_response(post(1024)),
        (200, b"203.0.113.9|1024".to_vec())
    );
    assert_eq!(Server::read_response(post(1025)).0, 413);

    // No other client needs its place, so only the idle limit closes it.
    let mut silent = server.connect();
    assert_eq!(silent.read(&mut [0]).expect("the end of the connection"), 0);

    // An upload that does not go on takes the only connection.
    let mut upload = server.connect();
    upload
        .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nhalf")
        .expect("send half a request");
    let next = post(1);
    next.set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set the read timeout");
    next.peek(&mut [0])
        .expect_err("a second connection was served");
    drop(upload);
    next.set_read_timeout(Some(REQUEST_BOUND))
        .expect("set the read timeout");
    assert_eq!(Server::read_response(next).0, 200);

    server.stop();
}

/// A flag wins over `ripht.toml`.
#[test]
fn serve_ends_a_page_at_its_request_timeout() {
    let fixture = Fixture::new();
    fs::write(
        fixture.app.join("ripht.toml"),
        "[serve]\nrequest_timeout = '1h'\n",
    )
    .expect("write ripht.toml");
    let server = Server::start_with(&fixture, &["--request-timeout", "1s"]);
    let sent = Instant::now();

    assert_eq!(server.get("/?case=sleep").0, 504);
    assert!(sent.elapsed() >= Duration::from_secs(1));

    server.stop();
}

#[test]
fn serve_and_doctor_name_the_variables_ripht_does_not_read() {
    let fixture = Fixture::new();
    let run = |command: &str, flags: &[&str]| {
        let mut command = fixture.ripht(command, flags);
        command.env("RIPHT_SERVE_WORKER", "4");
        output_within(&mut command, EXIT_BOUND)
    };
    let warning = "Unknown Ripht environment variable RIPHT_SERVE_WORKER. Check for a typo.";

    let doctor = run("doctor", &[]);
    assert!(doctor.status.success(), "{doctor:?}");
    assert_eq!(
        String::from_utf8_lossy(&doctor.stderr),
        format!("Warning: {warning}\n")
    );

    let doctor = run("doctor", &["--json"]);
    assert_eq!(
        json_report(&doctor, "doctor", true)["data"]["unknown_variables"],
        serde_json::json!(["RIPHT_SERVE_WORKER"])
    );
    assert!(doctor.stderr.is_empty(), "{doctor:?}");

    let serve = run("serve", &["--log-format", "json", "--public", "missing"]);
    let log = String::from_utf8_lossy(&serve.stderr);
    let event: Value = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {log}")))
        .find(|event: &Value| event["event"] == "server.variable_unknown")
        .unwrap_or_else(|| panic!("no warning in {log}"));
    assert_eq!(event["level"], "WARN");
    assert_eq!(event["variable"], "RIPHT_SERVE_WORKER");
    assert_eq!(event["message"], warning);
}

/// Without `--child-entry`, `ripht serve` ignores any `RIPHT_WORKER_CHILD_ENTRY`
/// in the parent environment, never leaks it into PHP, and `ripht_process_run`
/// returns `child_boot_unavailable`.
#[test]
fn serve_without_child_entry_refuses_child_boot_unavailable_and_ignores_env() {
    let fixture = Fixture::new();
    let mut command = Server::command(&fixture, &[]);
    command.env("RIPHT_WORKER_CHILD_ENTRY", "TestChild\\Entry::main");
    let server = Server::listening(command);

    let report = server.get_json("/?case=child");
    assert_eq!(report["child_entry"], false, "{report}");

    let run = server.get_json("/?case=round_trip");
    assert_eq!(run["run"]["kind"], "refused", "{run}");
    assert_eq!(run["run"]["reason"], "child_boot_unavailable", "{run}");

    server.stop();
}

/// Invalid `--child-entry` values fail before workers start and show the
/// expected `Class::method` form.
#[test]
fn serve_and_doctor_refuse_invalid_child_entry() {
    let fixture = Fixture::new();

    for (command, flags) in [
        (
            "serve",
            vec![
                "--log-format",
                "json",
                "--address",
                "127.0.0.1:0",
                "--child-entry",
                "not-a-method",
            ],
        ),
        ("doctor", vec!["--json", "--child-entry", "not-a-method"]),
    ] {
        let started = Instant::now();
        let output = output_within(&mut fixture.ripht(command, &flags), EXIT_BOUND);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "{command}: {text}");
        assert!(text.contains("Class::method"), "{command}: {text}");
        assert!(started.elapsed() < WORKER_STARTUP_TIMEOUT);
    }
}

/// Passing `--child-entry` when `vendor/autoload.php` is absent refuses to
/// start and names `ripht composer install`.
#[test]
fn serve_and_doctor_refuse_child_entry_without_autoload() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.app.join("vendor/autoload.php")).expect("remove autoload.php");

    for (command, flags) in [
        (
            "serve",
            vec![
                "--log-format",
                "json",
                "--address",
                "127.0.0.1:0",
                "--child-entry",
                "TestChild\\Entry::main",
            ],
        ),
        (
            "doctor",
            vec!["--json", "--child-entry", "TestChild\\Entry::main"],
        ),
    ] {
        let started = Instant::now();
        let output = output_within(&mut fixture.ripht(command, &flags), EXIT_BOUND);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "{command}: {text}");
        assert!(text.contains("child_autoload_missing"), "{command}: {text}");
        assert!(started.elapsed() < WORKER_STARTUP_TIMEOUT);

        if command == "doctor" {
            let error = &json_report(&output, "doctor", false)["error"];
            assert_eq!(error["code"], "child_autoload_missing", "{error}");
            assert_eq!(error["phase"], "application", "{error}");
            assert_eq!(
                error["next"],
                serde_json::json!(["ripht", "composer", "install"]),
                "{error}"
            );
        } else {
            assert_eq!(text.matches("composer install").count(), 1, "{text}");
        }
    }
}

/// `ripht serve` refuses a PHP build that records another PHP release
/// before any worker starts, naming both releases under a stable reason code.
#[test]
fn serve_refuses_a_build_recording_another_php() {
    let recorded = another_php();
    let fixture = Fixture::recording(recorded);
    let started = Instant::now();
    let output = output_within(
        &mut fixture.ripht(
            "serve",
            &["--log-format", "json", "--address", "127.0.0.1:0"],
        ),
        EXIT_BOUND,
    );
    let elapsed = started.elapsed();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let failure = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["event"] == "server.error")
        .unwrap_or_else(|| panic!("no server.error event; stderr:\n{stderr}"));

    assert!(
        !output.status.success(),
        "ripht serve served; stderr:\n{stderr}"
    );
    assert!(
        elapsed < WORKER_STARTUP_TIMEOUT,
        "refused after {elapsed:?}; stderr:\n{stderr}"
    );
    assert_eq!(failure["reason_code"], "php_version_mismatch", "{failure}");

    let message = failure["error"].as_str().unwrap_or_default();

    assert!(
        message.contains(recorded) && message.contains(PHP_VERSION),
        "{failure}"
    );
}

#[test]
fn serve_names_the_worker_program_it_cannot_run() {
    let mut fixture = Fixture::new();
    fixture.store = fixture.temp.path().join("runtime/default");
    let script = fixture.temp.path().join("worker");
    fs::write(&script, "#!/ripht/missing-interpreter\n").expect("write worker script");
    install_current_build(&fixture.store, |build| {
        support::write_bundle_with_worker_binary(build, &script, PHP_VERSION);
    });
    let output = output_within(&mut Server::command(&fixture, &[]), EXIT_BOUND);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let failure = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["event"] == "server.error")
        .unwrap_or_else(|| panic!("no server.error event; stderr:\n{stderr}"));
    let worker = fs::canonicalize(fixture.store.join("current/worker")).expect("worker path");

    assert!(!output.status.success(), "{failure}");
    assert_eq!(failure["reason_code"], "serve_worker_failed", "{failure}");
    assert_eq!(
        failure["error"],
        format!(
            "Ripht could not start PHP worker {}: No such file or directory (os error 2).",
            worker.display()
        ),
    );
}

/// `ripht doctor` reports a PHP build that records another PHP release as
/// a failed `php_version` check, and starts no worker.
#[test]
fn doctor_refuses_a_build_recording_another_php() {
    let recorded = another_php();
    let fixture = Fixture::recording(recorded);
    let output = output_within(&mut fixture.ripht("doctor", &["--json"]), EXIT_BOUND);
    let report = json_report(&output, "doctor", false);
    let probe = &report["data"]["application_probe"];
    let message = probe["error"].as_str().unwrap_or_default();

    assert_eq!(probe["phase"], "php_version", "{report}");
    assert_eq!(report["data"]["worker_startup"], "not_run", "{report}");
    assert!(
        message.contains(recorded) && message.contains(PHP_VERSION),
        "{report}"
    );
}

/// A `ripht` worker started from a PHP build that records another PHP
/// release refuses it before announcing readiness, naming both releases on
/// stderr and in the startup failure it sends the host.
#[test]
fn a_worker_refuses_a_build_recording_another_php() {
    let recorded = another_php();
    let fixture = Fixture::recording(recorded);
    let generation = fixture
        .store
        .join("current")
        .canonicalize()
        .expect("resolve the generation");
    let mut command = Command::new(generation.join("worker"));

    command
        .current_dir(&fixture.app)
        .env_clear()
        .env(WORKER_ENV, WORKER_TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // SAFETY: the hook runs in the child between fork and exec and calls only
    // `dup2`, which is async-signal-safe; it installs the application stdout
    // descriptor a host hands every worker.
    unsafe {
        command.pre_exec(|| {
            if libc::dup2(1, WORKER_APPLICATION_STDOUT_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }

            Ok(())
        });
    }

    let mut worker = command.spawn().expect("the worker starts");
    let mut stdin = worker.stdin.take().expect("stdin pipe");

    write_versioned_frame(
        &mut stdin,
        &WorkerInit::new(
            0,
            NonZeroU64::MIN,
            serde_json::json!({ "runtime_root": generation, "php_ini": [] }),
        ),
    )
    .expect("send the init frame");
    drop(stdin);

    let output = finish_within(worker, EXIT_BOUND);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "the worker served; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(recorded) && stderr.contains(PHP_VERSION),
        "stderr:\n{stderr}"
    );

    let failed: WorkerStartupFailed = read_versioned_frame(&mut output.stdout.as_slice())
        .expect("a startup failure, not a ready frame")
        .expect("one frame");

    assert!(
        failed.startup_failure.contains(recorded) && failed.startup_failure.contains(PHP_VERSION),
        "{}",
        failed.startup_failure
    );
}
