//! `ripht run -S` and `ripht run` on Windows: php's development server serves
//! a request, Ctrl-Break to its process group drains the request in flight, a
//! script cannot send a console event, and a copy of `ripht.exe` at another
//! path runs beside the original instead of dying attaching to its OPcache.
//!
//! Console events go only to a process group or console this test created.

#![cfg(windows)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The bound on every wait.
const DEADLINE: Duration = Duration::from_secs(30);
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CTRL_BREAK_EVENT: u32 = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    fn GetConsoleProcessList(processes: *mut u32, count: u32) -> u32;
}

const INDEX: &str = r#"<?php
$root = dirname(__DIR__);
if (isset($_GET['hold'])) {
    touch($root . '/held');
    $until = microtime(true) + 20;
    while (!is_file($root . '/release') && microtime(true) < $until) {
        usleep(5000);
        clearstatcache();
    }
    echo 'held';
    return;
}
if (isset($_GET['ctrl'])) {
    echo var_export(ini_set('disable_functions', ''), true), '|';
    try {
        sapi_windows_generate_ctrl_event(1);
        echo 'sent';
    } catch (Error $error) {
        echo $error->getMessage();
    }
    return;
}
echo 'ready';
"#;

fn ripht() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ripht"))
}

fn application() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("temporary application");
    fs::create_dir(directory.path().join("public")).expect("public directory");
    fs::write(directory.path().join("public/index.php"), INDEX).expect("index.php");
    directory
}

#[test]
fn the_development_server_serves_and_ctrl_break_drains_it() {
    // Without a console there is no process group to Ctrl-Break.
    let mut processes = [0_u32; 1];
    // SAFETY: the buffer holds the one entry the call is told it may write.
    if unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 1) } == 0 {
        return;
    }
    let directory = application();
    let mut server = Server::start(directory.path(), CREATE_NEW_PROCESS_GROUP);
    assert_eq!(server.get("/").expect("first request"), "ready");

    let held = server.hold();
    // SAFETY: the group is the server's, started with CREATE_NEW_PROCESS_GROUP;
    // this process is not in it.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, server.child.id()) };
    assert_ne!(sent, 0, "Ctrl-Break: {}", std::io::Error::last_os_error());
    server.wait_until_draining();
    fs::write(directory.path().join("release"), "").expect("release");

    let response = held.join().expect("request thread");
    assert_eq!(response.as_deref(), Ok("held"), "in-flight request");
    let status = server.exit_within(DEADLINE);
    assert_eq!(status.code(), Some(0), "{}", server.log());
}

#[test]
fn a_script_cannot_send_a_console_event() {
    let directory = application();
    // Its own console: a script that could send the event reaches only it.
    let server = Server::start(directory.path(), CREATE_NEW_CONSOLE);

    assert_eq!(
        server.get("/?ctrl").expect("script request"),
        "false|Call to undefined function sapi_windows_generate_ctrl_event()"
    );
    assert_eq!(server.get("/").expect("next request"), "ready");
}

#[test]
fn a_copy_of_ripht_at_another_path_runs_beside_it() {
    let directory = tempfile::tempdir().expect("temporary scripts");
    let scripts = directory.path();
    fs::write(scripts.join("shared.php"), "<?php return 1;").expect("shared.php");
    fs::write(
        scripts.join("holder.php"),
        r#"<?php
require __DIR__ . DIRECTORY_SEPARATOR . 'shared.php';
touch(__DIR__ . '/holding');
$until = microtime(true) + 20;
while (!is_file(__DIR__ . '/done') && microtime(true) < $until) {
    usleep(5000);
    clearstatcache();
}
"#,
    )
    .expect("holder.php");
    fs::write(
        scripts.join("checker.php"),
        "<?php echo var_export(opcache_is_script_cached(__DIR__ . DIRECTORY_SEPARATOR . 'shared.php'), true);",
    )
    .expect("checker.php");
    let copy = scripts.join("copy").join("ripht.exe");
    fs::create_dir(copy.parent().expect("copy directory")).expect("copy directory");
    fs::copy(ripht(), &copy).expect("copy ripht.exe");

    let mut holder = ChildGuard(
        php(&ripht(), scripts, "holder.php")
            .spawn()
            .expect("holder"),
    );
    let deadline = Instant::now() + DEADLINE;
    while !scripts.join("holding").is_file() {
        assert!(
            Instant::now() < deadline,
            "the holder never cached its script"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let same = output(php(&ripht(), scripts, "checker.php"));
    let other = output(php(&copy, scripts, "checker.php"));
    fs::write(scripts.join("done"), "").expect("done");
    let holder_status = wait_within(&mut holder.0, DEADLINE);

    assert_eq!(same, (Some(0), "true".to_owned()), "the same ripht.exe");
    assert_eq!(other, (Some(0), "false".to_owned()), "a copy of ripht.exe");
    assert!(holder_status.success(), "{holder_status:?}");
}

/// `program run` of `script` in `directory`, with OPcache on and caching
/// files however recently written.
fn php(program: &Path, directory: &Path, script: &str) -> Command {
    let mut command = Command::new(program);
    command
        .args(["run", "-d", "opcache.enable_cli=1"])
        .args(["-d", "opcache.file_update_protection=0", script])
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// The exit code and the output of `command`, which writes little.
fn output(mut command: Command) -> (Option<i32>, String) {
    let mut child = ChildGuard(command.spawn().expect("ripht run"));
    let status = wait_within(&mut child.0, DEADLINE);
    let mut text = String::new();
    if let Some(mut stdout) = child.0.stdout.take() {
        stdout.read_to_string(&mut text).expect("read stdout");
    }
    if let Some(mut stderr) = child.0.stderr.take() {
        stderr.read_to_string(&mut text).expect("read stderr");
    }
    (status.code(), text)
}

/// A process this test started, killed by its exact PID when dropped while it
/// still runs.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// `ripht run -S 127.0.0.1:0 -t public`, killed by its exact PID when
/// dropped while it still runs; its workers end with it, in their jobs.
struct Server {
    child: Child,
    address: SocketAddr,
    root: PathBuf,
    log: mpsc::Receiver<String>,
    banner: String,
}

impl Server {
    fn start(root: &Path, flags: u32) -> Self {
        let mut child = Command::new(ripht())
            .args(["run", "-S", "127.0.0.1:0", "-t", "public"])
            .current_dir(root)
            .creation_flags(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("server starts");
        let stderr = child.stderr.take().expect("stderr is piped");
        let (lines, log) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        let banner = match log.recv_timeout(DEADLINE) {
            Ok(banner) => banner,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("no banner: {error}");
            }
        };
        let port = banner
            .split("(http://127.0.0.1:")
            .nth(1)
            .and_then(|rest| rest.split(')').next())
            .and_then(|port| port.parse::<u16>().ok());
        let server = Self {
            child,
            address: SocketAddr::from(([127, 0, 0, 1], port.unwrap_or(0))),
            root: root.to_owned(),
            log,
            banner,
        };
        assert!(port.is_some(), "{}", server.banner);
        server
    }

    fn get(&self, target: &str) -> Result<String, String> {
        get(self.address, target)
    }

    /// Starts a request that holds its worker until `release` exists, and
    /// returns once PHP is running it.
    fn hold(&self) -> JoinHandle<Result<String, String>> {
        let address = self.address;
        let held = thread::spawn(move || get(address, "/?hold"));
        let deadline = Instant::now() + DEADLINE;
        while !self.root.join("held").is_file() {
            assert!(Instant::now() < deadline, "the held request never started");
            thread::sleep(Duration::from_millis(10));
        }
        held
    }

    /// Waits until the server stops accepting, as it does once it begins to stop.
    fn wait_until_draining(&self) {
        let deadline = Instant::now() + DEADLINE;
        while TcpStream::connect_timeout(&self.address, Duration::from_millis(200)).is_ok() {
            assert!(Instant::now() < deadline, "the server kept accepting");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn exit_within(&mut self, bound: Duration) -> ExitStatus {
        wait_within(&mut self.child, bound)
    }

    fn log(&self) -> String {
        let mut log = format!("{}\n", self.banner);
        while let Ok(line) = self.log.try_recv() {
            log.push_str(&line);
            log.push('\n');
        }
        log
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// `child`'s exit status; past `bound` it is killed and the test fails.
fn wait_within(child: &mut Child, bound: Duration) -> ExitStatus {
    let deadline = Instant::now() + bound;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("still running after {bound:?}; killed");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// The body of a `200` response to `target`; anything else is an error.
fn get(address: SocketAddr, target: &str) -> Result<String, String> {
    let request = || -> std::io::Result<String> {
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
        stream.set_read_timeout(Some(DEADLINE))?;
        write!(
            stream,
            "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    };
    let response = request().map_err(|error| error.to_string())?;
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    if !head.starts_with("HTTP/1.1 200 ") && !head.starts_with("HTTP/1.0 200 ") {
        return Err(format!("not a 200: {head}"));
    }
    Ok(body.to_owned())
}
