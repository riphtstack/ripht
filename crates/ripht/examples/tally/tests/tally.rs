//! The built executable, alone in an empty directory, serves its PHP app and
//! runs scripts with the app's classes. On Windows, the directory `app` is
//! beside it.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

type Outcome<T = ()> = Result<T, Box<dyn Error>>;

const LIMIT: Duration = Duration::from_secs(30);
const WORKERS: usize = 4;

#[test]
fn several_workers_serve_the_app() -> Outcome {
    let tally = Tally::install()?;
    let server = tally.serve()?;

    let (_, body) = server.get("/invoices/1001")?;
    let invoice: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(
        invoice,
        serde_json::json!({"number": 1001, "customer": "Maple Metal", "total": "270.25"})
    );
    assert_eq!(server.workers()?.len(), WORKERS);

    let installed = if cfg!(windows) { 2 } else { 1 };
    assert_eq!(fs::read_dir(tally.directory.path())?.count(), installed);
    Ok(())
}

#[test]
fn a_script_outside_any_project_uses_the_apps_classes() -> Outcome {
    let tally = Tally::install()?;
    let scripts = tempfile::tempdir()?;
    fs::write(
        scripts.path().join("remind.php"),
        r#"<?php
$invoice = Tally\Invoice::numbered((int) $argv[1]);
echo "{$invoice->customer} owes {$invoice->total()}. ", stream_get_contents(STDIN), " {$argv[2]}\n";
exit(7);
"#,
    )?;

    let mut script = tally
        .command()
        .args(["run", "remind.php", "1001", "--by-mail"])
        .current_dir(scripts.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    script
        .stdin
        .take()
        .ok_or("no stdin")?
        .write_all(b"Please pay!")?;
    let output = script.wait_with_output()?;

    assert_eq!(
        String::from_utf8(output.stdout)?,
        "Maple Metal owes 270.25. Please pay! --by-mail\n"
    );
    assert_eq!(output.status.code(), Some(7));
    Ok(())
}

#[test]
fn a_php_child_prints_the_receipt() -> Outcome {
    let tally = Tally::install()?;
    let server = tally.serve()?;

    let (worker, receipt) = server.get("/receipts/1001")?;

    let printer = receipt
        .strip_prefix("Receipt 1001\nMaple Metal paid 270.25.\nPrinted by process ")
        .ok_or_else(|| receipt.clone())?;
    assert_ne!(printer.trim_end().parse::<u32>()?, worker);
    Ok(())
}

#[test]
fn a_page_that_fails_is_logged_and_hides_the_reason() -> Outcome {
    let tally = Tally::install()?;
    let log = tally.cache.path().join("log");
    let server = tally.serve_logging_to(fs::File::create(&log)?.into())?;

    let mut response = String::new();
    server
        .request("/invoices/1000")?
        .read_to_string(&mut response)?;

    assert!(response.starts_with("HTTP/1.0 500 "), "{response}");
    assert!(
        response.ends_with("\r\n\r\nThis page failed. Please try again later.\n"),
        "{response}"
    );
    wait_until("the error is logged", || {
        Ok(fs::read_to_string(&log)?.contains("There is no invoice 1000."))
    })?;
    drop(server);
    let log = fs::read_to_string(log)?;
    assert_eq!(log.matches("There is no invoice 1000.").count(), 1, "{log}");
    assert!(log.contains("Invoice.php"), "{log}");
    Ok(())
}

#[test]
fn a_killed_worker_is_replaced() -> Outcome {
    let tally = Tally::install()?;
    let server = tally.serve()?;
    let killed = *server.workers()?.first().ok_or("no worker")?;

    let kill = if cfg!(windows) {
        Command::new("taskkill")
            .args(["/F", "/PID", &killed.to_string()])
            .status()?
    } else {
        Command::new("kill")
            .args(["-KILL", &killed.to_string()])
            .status()?
    };

    assert!(kill.success());
    // A request that reaches the worker as it dies gets a 502.
    wait_until("a new worker takes its place", || {
        Ok(server
            .workers()
            .is_ok_and(|workers| workers.len() == WORKERS && !workers.contains(&killed)))
    })
}

#[test]
fn a_second_server_shares_the_unpacked_app() -> Outcome {
    let tally = Tally::install()?;
    let first = tally.serve()?;
    let second = tally.serve()?;
    if cfg!(unix) {
        assert_eq!(
            fs::read_dir(tally.cache.path().join("ripht/apps"))?.count(),
            1
        );
    }

    first.get("/invoices/1001")?;
    drop(first);
    second.get("/invoices/1001")?;
    tally.serve()?.get("/invoices/1001")?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn sigterm_lets_a_page_finish() -> Outcome {
    let tally = Tally::install()?;
    let log = tally.cache.path().join("log");
    let mut server = tally.serve_logging_to(fs::File::create(&log)?.into())?;
    let mut page = server.request("/month-end")?;
    wait_until("the page starts", || {
        Ok(fs::read_to_string(&log)?.contains("closing the month"))
    })?;

    server.signal(libc::SIGTERM)?;
    wait_until("the server closes its port", || {
        Ok(TcpStream::connect(server.address).is_err())
    })?;
    let mut response = String::new();
    page.read_to_string(&mut response)?;

    assert!(
        response.ends_with("\r\n\r\nThe month closed at 2713.75.\n"),
        "{response}"
    );
    server.assert_ended()
}

#[cfg(unix)]
#[test]
fn a_closed_terminal_ends_every_process() -> Outcome {
    let tally = Tally::install()?;
    let (window, terminal) = open_terminal()?;
    let window = show(window);
    let mut server = tally.serve_on(terminal)?;
    let workers = server.workers()?;

    drop(window);

    server.assert_ended()?;
    for worker in workers {
        assert!(is_gone(worker.try_into()?), "worker {worker} is left");
    }
    TcpListener::bind(server.address)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_terminal_can_close_with_unread_lines() -> Outcome {
    let tally = Tally::install()?;
    let (window, terminal) = open_terminal()?;
    let mut server = tally.serve_on(terminal)?;

    drop(window);

    server.assert_ended()
}

/// The executable in a directory of its own, with an empty cache.
struct Tally {
    directory: TempDir,
    cache: TempDir,
}

impl Tally {
    fn install() -> Outcome<Self> {
        let tally = Self {
            directory: tempfile::tempdir()?,
            cache: tempfile::tempdir()?,
        };
        let built = env!("CARGO_BIN_EXE_tally");
        // macOS takes seconds to check a new file before it runs it, and Windows
        // deletes no name of a file that still runs.
        if cfg!(windows) || fs::hard_link(built, tally.executable()).is_err() {
            fs::copy(built, tally.executable())?;
        }
        #[cfg(windows)]
        copy_directory(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("app"),
            &tally.directory.path().join("app"),
        )?;
        Ok(tally)
    }

    fn executable(&self) -> std::path::PathBuf {
        let name = format!("tally{}", std::env::consts::EXE_SUFFIX);
        self.directory.path().join(name)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(self.executable());
        command
            .current_dir(self.directory.path())
            .env("XDG_CACHE_HOME", self.cache.path())
            .stdin(Stdio::null());
        command
    }

    fn serve(&self) -> Outcome<Server> {
        self.serve_logging_to(Stdio::inherit())
    }

    fn serve_logging_to(&self, log: Stdio) -> Outcome<Server> {
        let mut command = self.command();
        command.stderr(log);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        Server::start(command)
    }

    #[cfg(unix)]
    fn serve_on(&self, terminal: fs::File) -> Outcome<Server> {
        let mut command = self.command();
        command
            .stdin(terminal.try_clone()?)
            .stdout(terminal.try_clone()?)
            .stderr(terminal);
        // SAFETY: the closure makes only async-signal-safe system calls.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut command, || {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Server::start(command)
    }
}

/// `tally serve`, which leads a process group of its own on macOS and Linux.
struct Server {
    process: Child,
    address: SocketAddr,
}

impl Server {
    fn start(mut command: Command) -> Outcome<Self> {
        let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let process = command.args(["serve", &address.to_string()]).spawn()?;
        let mut server = Self { process, address };
        wait_until("the server listens", || {
            if let Some(status) = server.process.try_wait()? {
                return Err(format!("the server ended: {status}").into());
            }
            Ok(TcpStream::connect(address).is_ok())
        })?;
        Ok(server)
    }

    fn request(&self, target: &str) -> io::Result<TcpStream> {
        let mut stream = TcpStream::connect(self.address)?;
        stream.set_read_timeout(Some(LIMIT))?;
        write!(stream, "GET {target} HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        Ok(stream)
    }

    /// The process ID of the worker that responded, and the page.
    fn get(&self, target: &str) -> Outcome<(u32, String)> {
        let mut response = String::new();
        self.request(target)?.read_to_string(&mut response)?;
        let (head, body) = response.split_once("\r\n\r\n").ok_or("no body")?;
        let worker = head
            .lines()
            .find_map(|line| line.strip_prefix("x-tally-worker: "))
            .ok_or_else(|| response.clone())?;
        Ok((worker.parse()?, body.to_owned()))
    }

    /// The process IDs of the workers that respond when as many slow pages as
    /// there are workers run at once.
    fn workers(&self) -> Outcome<BTreeSet<u32>> {
        thread::scope(|scope| {
            let pages = [(); WORKERS].map(|()| {
                scope.spawn(|| self.get("/month-end").map_err(|error| error.to_string()))
            });
            pages
                .into_iter()
                .map(|page| Ok(page.join().expect("the client thread")?.0))
                .collect()
        })
    }

    #[cfg(unix)]
    fn group(&self) -> libc::pid_t {
        self.process.id().try_into().expect("a process ID")
    }

    #[cfg(unix)]
    fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        // SAFETY: `kill` reads only its two integers, and the process is this
        // test's child.
        match unsafe { libc::kill(self.group(), signal) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Waits for the server's exit, which reports requests it abandoned. The
    /// process that forked its workers ends right after it.
    #[cfg(unix)]
    fn assert_ended(&mut self) -> Outcome {
        wait_until("the server ends", || Ok(self.process.try_wait()?.is_some()))?;
        assert!(self.process.wait()?.success());
        wait_until("its processes end", || Ok(is_gone(-self.group())))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> Outcome<bool>) -> Outcome {
    let until = Instant::now() + LIMIT;
    while !done()? {
        if Instant::now() > until {
            return Err(format!("timed out waiting until {what}").into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Whether no process has the ID `target`, or is in the group `-target`.
#[cfg(unix)]
fn is_gone(target: libc::pid_t) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    let found = unsafe { libc::kill(target, 0) };
    found == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// The end of a new terminal that its window holds, and the end its programs
/// use. Dropping the first closes the terminal.
#[cfg(unix)]
fn open_terminal() -> Outcome<(fs::File, fs::File)> {
    use std::ffi::{CStr, OsStr};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let window = fs::File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open("/dev/ptmx")?;
    let descriptor = window.as_raw_fd();
    // SAFETY: the descriptor is open, and the name `ptsname` returns is copied
    // before anything else asks for one.
    let name = unsafe {
        if libc::grantpt(descriptor) != 0 || libc::unlockpt(descriptor) != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let name = libc::ptsname(descriptor);
        if name.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        CStr::from_ptr(name).to_owned()
    };
    let programs = fs::File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(OsStr::from_bytes(name.to_bytes()))?;
    Ok((window, programs))
}

/// Reads what is written to `window` until the returned value is dropped, which
/// closes it.
#[cfg(unix)]
fn show(mut window: fs::File) -> mpsc::Sender<()> {
    let (close, closed) = mpsc::channel();
    thread::spawn(move || {
        let mut shown = Vec::new();
        while closed.recv_timeout(Duration::from_millis(10)) == Err(RecvTimeoutError::Timeout) {
            let _ = window.read_to_end(&mut shown);
        }
    });
    close
}

#[cfg(windows)]
fn copy_directory(from: &std::path::Path, to: &std::path::Path) -> io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_directory(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
