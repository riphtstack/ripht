//! `ripht run -S` against stock `php -S`: the same document root and router,
//! the same requests, and the same status, content type, `Allow` and body.
//! `PHP_SAPI` is the one difference, `cli` here and `cli-server` in php.

#![cfg(any(target_os = "macos", target_os = "linux"))]

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use support::isolated_command;

/// The bound on every wait: a server's banner, a response, an exit.
const DEADLINE: Duration = Duration::from_secs(30);

fn ripht() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ripht"))
}

fn stock_php() -> PathBuf {
    std::env::var_os("RIPHT_STOCK_PHP")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("RIPHT_PHP_SAPI_PREFIX")
                .map(|prefix| PathBuf::from(prefix).join("bin/php"))
        })
        .expect("RIPHT_STOCK_PHP or RIPHT_PHP_SAPI_PREFIX names a stock php")
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port")
        .port()
}

/// A server process, stopped by its exact PID when dropped, even when a test
/// panics before stopping it.
struct Server {
    child: Child,
    port: u16,
    /// The lines the server writes on stderr, read on their own thread so
    /// every wait for one has a deadline.
    log: Receiver<String>,
    banner: String,
}

impl Server {
    /// Runs `program` with `prefix` (such as `run`), then `-S` on a free
    /// port, then `router`, and waits for its banner.
    fn start(program: PathBuf, prefix: &[&str], router: Option<&str>, cwd: &Path) -> Self {
        let port = free_port();
        let mut child = isolated_command(program, &cwd.join(".ripht-test-home"))
            .args(prefix)
            .arg("-S")
            .arg(format!("127.0.0.1:{port}"))
            .args(router)
            .current_dir(cwd)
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
        let mut server = Self {
            child,
            port,
            log,
            banner: String::new(),
        };
        server.banner = server
            .log
            .recv_timeout(DEADLINE)
            .expect("the server writes its banner");
        assert!(server.banner.ends_with(") started"), "{}", server.banner);
        server
    }

    fn request(&self, method: &str, target: &str) -> Response {
        self.request_as(&format!("127.0.0.1:{}", self.port), method, target)
    }

    fn request_as(&self, host: &str, method: &str, target: &str) -> Response {
        let mut stream = connect(self.port);
        // One write: php's parser drops a request line split across reads.
        let request =
            format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).expect("write request");
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).expect("status line");
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("header line");
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            }
        }
        let mut body = Vec::new();
        reader.read_to_end(&mut body).expect("body");
        Response {
            status: status.trim_end().to_string(),
            content_type: header(&headers, "content-type"),
            allow: header(&headers, "allow"),
            validators: header(&headers, "etag").is_some()
                || header(&headers, "last-modified").is_some(),
            // php 8.4's error page has no viewport tag; Ripht writes 8.5's page.
            body: String::from_utf8_lossy(&body)
                .replace("cli-server", "cli")
                .replace(
                    r#"<meta name="viewport" content="width=device-width, initial-scale=1">"#,
                    "",
                ),
        }
    }

    /// Stops the server with SIGTERM and returns what it wrote on stderr.
    fn stop(self) -> String {
        self.stop_by(libc::SIGTERM).0
    }

    fn stop_by(mut self, signal: libc::c_int) -> (String, ExitStatus) {
        // SAFETY: `kill` takes the exact PID of the child this value owns,
        // which is not reaped until `exit_within` sees it exit.
        unsafe { libc::kill(self.child.id() as libc::pid_t, signal) };
        let status = self
            .exit_within(DEADLINE)
            .expect("the server exits after the signal");
        let mut log = format!("{}\n", self.banner);
        let deadline = Instant::now() + DEADLINE;
        while let Ok(line) = self
            .log
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            log.push_str(&line);
            log.push('\n');
        }
        (log, status)
    }

    /// The server's exit status once it exits, or `None` past `bound`.
    fn exit_within(&mut self, bound: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + bound;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    /// SIGTERM first, so the server stops its workers; SIGKILL after a bound.
    /// A server already reaped is never signaled: its PID may be reused.
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(None)) {
            return;
        }
        // SAFETY: `kill` takes the exact PID of the child this value owns,
        // which `try_wait` just found running and so is not reaped.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        if self.exit_within(Duration::from_secs(10)).is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A connection to the server on `port` whose reads and writes time out.
fn connect(port: u16) -> TcpStream {
    let stream = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), DEADLINE)
        .expect("connect");
    stream
        .set_read_timeout(Some(DEADLINE))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(DEADLINE))
        .expect("write timeout");
    stream
}

/// `command`'s output once it exits; past [`DEADLINE`] it is killed and the
/// test fails.
fn output_within_deadline(command: &mut Command) -> Output {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the command starts");
    let id = child.id();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    match receiver.recv_timeout(DEADLINE) {
        Ok(output) => output.expect("the command's output"),
        Err(_) => {
            // SAFETY: the child is not reaped while `wait_with_output` waits.
            unsafe { libc::kill(id as libc::pid_t, libc::SIGKILL) };
            panic!("{command:?} ran past {DEADLINE:?}");
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Response {
    status: String,
    content_type: Option<String>,
    allow: Option<String>,
    validators: bool,
    body: String,
}

fn header(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, value)| value.clone())
}

fn fixture() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("directory");
    let root = directory.path().join("root");
    for sub in ["sub", "empty", "docs"] {
        std::fs::create_dir_all(root.join(sub)).expect("directory");
    }
    std::fs::write(
        root.join("index.php"),
        r#"<?php echo "index:", $_SERVER["SCRIPT_NAME"], "|", $_SERVER["PATH_INFO"] ?? "-", "|", $_SERVER["PHP_SELF"], "|", basename($_SERVER["SCRIPT_FILENAME"]), "|", $_SERVER["SERVER_SOFTWARE"], "|", $_SERVER["QUERY_STRING"] ?? "-", "|", PHP_SAPI;"#,
    )
    .expect("index.php");
    std::fs::write(root.join("sub/app.css"), "body{}").expect("css");
    std::fs::write(root.join("sub/data.json"), "{}").expect("json");
    std::fs::write(root.join("sub/plain"), "plain").expect("plain");
    std::fs::write(root.join("docs/index.html"), "<h1>docs</h1>").expect("docs");
    std::fs::write(root.join("Upper.PHP"), "<?php echo 'upper';").expect("upper");
    std::fs::write(
        root.join("slow.php"),
        r#"<?php usleep(400000); echo "slow";"#,
    )
    .expect("slow.php");
    std::fs::write(
        root.join("elog.php"),
        r#"<?php error_log("hello-from-error-log"); echo "logged";"#,
    )
    .expect("elog.php");
    std::fs::write(
        root.join("name.php"),
        r#"<?php echo $_SERVER["SERVER_NAME"], "|", $_SERVER["SERVER_PORT"] > 0 ? "port" : "none";"#,
    )
    .expect("name.php");
    std::fs::write(
        root.join("ini.php"),
        r#"<?php foreach (["html_errors", "log_errors", "display_errors", "output_buffering", "implicit_flush"] as $name) { echo $name, "=", var_export(ini_get($name), true), ";"; }"#,
    )
    .expect("ini.php");
    std::fs::write(
        directory.path().join("router.php"),
        r#"<?php
if (str_starts_with($_SERVER["REQUEST_URI"], "/sub/") || $_SERVER["REQUEST_URI"] === "/index.php") { return false; }
echo "router:", $_SERVER["REQUEST_URI"], "|", basename($_SERVER["SCRIPT_FILENAME"]);
"#,
    )
    .expect("router");
    directory
}

#[test]
fn ripht_serves_as_php_s_development_server() {
    let directory = fixture();
    let root = directory.path().join("root");
    let stock = Server::start(stock_php(), &[], None, &root);
    let ripht = Server::start(ripht(), &["run"], None, &root);

    for (method, target) in [
        ("GET", "/sub/app.css"),
        ("GET", "/sub/data.json"),
        ("GET", "/sub/plain"),
        ("HEAD", "/sub/app.css"),
        ("GET", "/"),
        ("GET", "/deep/path?x=1&y=2"),
        ("GET", "/index.php/a/b"),
        ("GET", "/docs/"),
        ("GET", "/docs"),
        ("GET", "/Upper.PHP"),
        ("GET", "/empty/x"),
        ("GET", "/index.php/"),
        ("GET", "/index.php/a/"),
        ("GET", "/x/../%2e%2e/sub/./app.css"),
        ("GET", "/elog.php"),
        // The 404 page escapes the target; hyper refuses a raw `<` before it
        // reaches the server, where php accepts it.
        ("GET", "/empty/a&b'c"),
        ("DELETE", "/sub/app.css"),
        ("PUT", "/sub/app.css"),
        ("POST", "/sub/app.css"),
    ] {
        assert_eq!(
            ripht.request(method, target),
            stock.request(method, target),
            "{method} {target}"
        );
    }

    // `SERVER_NAME` is the `-S` host, whatever the request's `Host`.
    assert_eq!(
        ripht.request_as("example.test:9999", "GET", "/name.php"),
        stock.request_as("example.test:9999", "GET", "/name.php"),
    );

    let log = ripht.stop();
    assert!(
        log.lines()
            .any(|line| line.ends_with("] hello-from-error-log")),
        "{log}"
    );
    let request_line = log
        .lines()
        .find(|line| line.contains("]: GET /deep/path?x=1&y=2"))
        .unwrap_or_else(|| panic!("no request line in {log}"));
    assert!(
        request_line.contains(" [200]: GET /deep/path?x=1&y=2"),
        "{request_line}"
    );
    assert!(
        log.lines().next().is_some_and(|line| line
            .contains(" Development Server (http://127.0.0.1:")
            && line.ends_with(") started")),
        "{log}"
    );
}

#[test]
fn a_router_runs_first_and_declines_to_the_file_or_script() {
    let directory = fixture();
    let root = directory.path().join("root");
    let stock = Server::start(stock_php(), &[], Some("../router.php"), &root);
    let ripht = Server::start(ripht(), &["run"], Some("../router.php"), &root);

    for (method, target) in [
        ("GET", "/sub/app.css"),
        ("GET", "/sub/missing.css"),
        ("GET", "/index.php"),
        ("GET", "/page"),
        ("GET", "/empty/x"),
        ("DELETE", "/sub/app.css"),
        // The router sees a method php refuses for a file, and a path the
        // host's strict parser would refuse.
        ("DELETE", "/Upper.PHP"),
        ("PUT", "/docs/index.html"),
        ("GET", "/a/../page"),
    ] {
        assert_eq!(
            ripht.request(method, target),
            stock.request(method, target),
            "{method} {target}"
        );
    }
}

/// A document root without an index, with `public/storage` linked to
/// `storage/app/public` outside it, and a router that declines every request.
fn linked_fixture() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("directory");
    let public = directory.path().join("public");
    let storage = directory.path().join("storage/app/public");
    std::fs::create_dir_all(&public).expect("public");
    std::fs::create_dir_all(&storage).expect("storage");
    std::fs::write(storage.join("app.css"), "body{}").expect("css");
    std::fs::write(
        storage.join("run.php"),
        r#"<?php echo "run:", $_SERVER["SCRIPT_NAME"], "|", $_SERVER["PATH_INFO"] ?? "-";"#,
    )
    .expect("run.php");
    std::fs::write(
        storage.join("where.php"),
        r#"<?php echo $_SERVER["SCRIPT_FILENAME"];"#,
    )
    .expect("where.php");
    std::fs::write(directory.path().join("outside-secret.txt"), "secret").expect("outside");
    std::fs::write(directory.path().join("router.php"), "<?php return false;").expect("router");
    std::os::unix::fs::symlink("../storage/app/public", public.join("storage"))
        .expect("storage link");
    std::fs::write(storage.join("page.inc"), "<?php echo 'page';").expect("page.inc");
    std::os::unix::fs::symlink("page.inc", storage.join("page.php")).expect("page.php link");
    std::os::unix::fs::symlink("run.php", storage.join("run.txt")).expect("run.txt link");
    directory
}

#[test]
fn a_directory_linked_into_the_document_root_is_served_as_php_serves_it() {
    let directory = linked_fixture();
    let public = directory.path().join("public");
    let resolved = directory
        .path()
        .join("storage/app/public/where.php")
        .canonicalize()
        .expect("resolved script");

    for router in [None, Some("../router.php")] {
        let stock = Server::start(stock_php(), &[], router, &public);
        let ripht = Server::start(ripht(), &["run"], router, &public);

        for target in [
            "/storage/app.css",
            "/storage/run.php",
            "/storage/run.php/a/b",
            "/storage/page.php",
            "/../outside-secret.txt",
            "/%2e%2e/outside-secret.txt",
            "/storage/../../outside-secret.txt",
        ] {
            assert_eq!(
                ripht.request("GET", target),
                stock.request("GET", target),
                "{router:?} GET {target}"
            );
        }
        if router.is_none() {
            assert!(
                ripht
                    .request("GET", "/../outside-secret.txt")
                    .status
                    .ends_with(" 404 Not Found"),
                "the traversal stays inside the root"
            );
        }

        // php goes by a link's own name; Ripht also runs one that leads to a
        // `.php` file.
        assert_eq!(
            ripht.request("GET", "/storage/run.txt").body,
            "run:/storage/run.txt|-",
            "{router:?}"
        );

        // php reports the link's path; Ripht reports where it leads.
        assert_eq!(
            ripht.request("GET", "/storage/where.php").body,
            resolved.to_str().expect("UTF-8 path"),
            "{router:?}"
        );
    }
}

#[test]
fn a_signal_ends_the_server_as_it_ends_php() {
    let directory = fixture();
    let cwd = directory.path();
    // php prints its banner before it installs its SIGINT handler; a served
    // request proves the handler is in place.
    let serving = |server: Server| {
        server.request("GET", "/");
        server
    };
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let stock = serving(Server::start(stock_php(), &["-t", "root"], None, cwd));
        let (_, stock) = stock.stop_by(signal);
        let ripht = serving(Server::start(ripht(), &["run", "-t", "root"], None, cwd));
        let (_, ripht) = ripht.stop_by(signal);
        assert_eq!(
            (ripht.code(), ripht.signal()),
            (stock.code(), stock.signal()),
            "signal {signal}"
        );
    }

    // SIGHUP ends php; Ripht exits with the status a shell reports for that.
    let php = serving(Server::start(stock_php(), &["-t", "root"], None, cwd));
    let server = serving(Server::start(ripht(), &["run", "-t", "root"], None, cwd));
    assert_eq!(php.stop_by(libc::SIGHUP).1.signal(), Some(libc::SIGHUP));
    assert_eq!(
        server.stop_by(libc::SIGHUP).1.code(),
        Some(128 + libc::SIGHUP)
    );

    // SIGINT lets the request in flight finish.
    let in_flight = |program: PathBuf, prefix: &[&str]| {
        let server = Server::start(program, prefix, None, cwd);
        let port = server.port;
        let request = thread::spawn(move || {
            let mut stream = connect(port);
            stream
                .write_all(b"GET /slow.php HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .expect("write request");
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            response
        });
        thread::sleep(Duration::from_millis(150));
        server.stop_by(libc::SIGINT);
        let response = request.join().expect("request thread");
        let status = response.lines().next().unwrap_or_default().to_string();
        (status, response.ends_with("\r\n\r\nslow"))
    };
    assert_eq!(
        in_flight(ripht(), &["run", "-t", "root"]),
        in_flight(stock_php(), &["-t", "root"])
    );
}

#[test]
fn nohup_keeps_the_server_running_through_sighup() {
    let directory = fixture();
    let ripht = ripht();
    let command = [ripht.to_str().expect("UTF-8 path"), "run", "-t", "root"];
    let server = Server::start("/usr/bin/nohup".into(), &command, None, directory.path());

    // SAFETY: `kill` takes the exact PID of the child `server` owns.
    unsafe { libc::kill(server.child.id() as libc::pid_t, libc::SIGHUP) };
    thread::sleep(Duration::from_millis(500));

    assert!(server.request("GET", "/").status.contains("200"));
}

#[test]
fn a_bad_document_root_or_address_is_refused_as_php_refuses_it() {
    let directory = fixture();
    let file = directory.path().join("router.php");
    for args in [
        vec![
            "-S".to_string(),
            "127.0.0.1:1".to_string(),
            "-t".to_string(),
            "absent".to_string(),
        ],
        vec![
            "-S".to_string(),
            "127.0.0.1:1".to_string(),
            "-t".to_string(),
            file.display().to_string(),
        ],
        vec!["-S".to_string(), "no-port".to_string()],
        vec!["-S".to_string(), "127.0.0.1:99999".to_string()],
        vec!["-S".to_string(), "127.0.0.1:80x".to_string()],
        vec!["-S".to_string(), "127.0.0.1:-1".to_string()],
        vec!["-S".to_string(), "[::1]8080".to_string()],
    ] {
        let stock = output_within_deadline(
            isolated_command(stock_php(), &directory.path().join(".ripht-test-home"))
                .args(&args)
                .current_dir(directory.path()),
        );
        let ripht = output_within_deadline(
            isolated_command(ripht(), &directory.path().join(".ripht-test-home"))
                .arg("run")
                .args(&args)
                .current_dir(directory.path()),
        );
        assert_eq!(
            String::from_utf8_lossy(&ripht.stderr),
            String::from_utf8_lossy(&stock.stderr),
            "{args:?}"
        );
        assert_eq!(ripht.status.code(), stock.status.code(), "{args:?}");
    }
}

/// php's own server starts without the entries it loses.
#[test]
fn a_define_php_cannot_read_stops_the_server() {
    let directory = fixture();
    let ripht = output_within_deadline(
        isolated_command(ripht(), &directory.path().join(".ripht-test-home"))
            .args(["run", "-d", "user_agent=Mozilla (x)", "-S"])
            .arg(format!("127.0.0.1:{}", free_port()))
            .args(["-t", "root"])
            .current_dir(directory.path()),
    );
    let stderr = String::from_utf8_lossy(&ripht.stderr);

    assert_eq!(ripht.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(r#"PHP cannot read the value of the INI directive "user_agent""#),
        "{stderr}"
    );
}

/// A section in an entry's value takes in the entries after it, the one that
/// turns upload progress off among them.
#[test]
fn the_server_never_starts_with_upload_progress_on() {
    let directory = fixture();
    std::fs::write(
        directory.path().join("on.ini"),
        "session.upload_progress.enabled=1\n",
    )
    .expect("write on.ini");
    let ripht = output_within_deadline(
        isolated_command(ripht(), &directory.path().join(".ripht-test-home"))
            .args([
                "run",
                "-c",
                "on.ini",
                "-d",
                "user_agent=''\t[PATH=/x]",
                "-S",
            ])
            .arg(format!("127.0.0.1:{}", free_port()))
            .args(["-t", "root"])
            .current_dir(directory.path()),
    );
    let stderr = String::from_utf8_lossy(&ripht.stderr);

    assert_eq!(ripht.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Failed to listen on"), "{stderr}");
}

#[test]
fn the_engine_takes_php_defaults_and_the_command_line_ini() {
    let directory = fixture();
    let root = directory.path().join("root");
    for directives in [
        &[][..],
        &[
            "-d",
            "html_errors=0",
            "-d",
            "display_errors=0",
            "-d",
            "output_buffering=1",
        ],
    ] {
        let stock = Server::start(stock_php(), directives, None, &root);
        let prefix = std::iter::once("run")
            .chain(directives.iter().copied())
            .collect::<Vec<_>>();
        let ripht = Server::start(ripht(), &prefix, None, &root);
        assert_eq!(
            ripht.request("GET", "/ini.php"),
            stock.request("GET", "/ini.php"),
            "{directives:?}"
        );
    }
}
