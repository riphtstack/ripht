//! `ripht run` under SIGINT and SIGTERM: a script that does not take the signal
//! exits by it at once, with the standard descriptors blocking again; a script
//! that takes it with `pcntl_signal` keeps it; processes the script starts keep
//! the default dispositions. A `Ripht\Runtime\Runtime` subscribes to the
//! `"signals"` endpoint: the first signal unwinds it through its `onReap` hooks
//! and the process still exits by the signal; a second signal, or a run that
//! does not end within the bound, forces the exit.
//!
//! Each case waits for the script to print `READY` on stderr before signalling,
//! so the signal lands while PHP runs. A process that exits by a signal shows
//! it as `ExitStatus::signal()`, the way a shell reports `128 + n`.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::io::{self, BufRead, BufReader, Read, pipe};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::pty::openpty;
use tempfile::TempDir;

const CASE_DEADLINE: Duration = Duration::from_secs(30);

/// How long a script may take to print `READY`.
const READY_DEADLINE: Duration = Duration::from_secs(20);

/// How long `ripht run` may take to exit once it received a signal PHP does not
/// handle: the forced exit's handler join plus scheduling slack.
const FORCED_EXIT_BOUND: Duration = Duration::from_secs(3);

/// The prefix of the one line a forced exit writes to stderr.
const FORCED_EXIT_NOTICE: &str = "ripht: ";

struct Exited {
    status: ExitStatus,
    after_signal: Duration,
    stderr: Vec<u8>,
}

fn application(script: &str) -> TempDir {
    let root = tempfile::tempdir().expect("temporary application directory");

    fs::write(root.path().join("main.php"), script).expect("write main.php");

    root
}

fn ripht_run(application: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ripht"));

    command.arg("run").arg(application.join("main.php"));

    command
}

/// The stderr a script wrote after `READY`: every line as it arrives, and all
/// of it once the process closed the pipe.
struct Stderr {
    lines: mpsc::Receiver<String>,
    drain: thread::JoinHandle<Vec<u8>>,
}

impl Stderr {
    /// Waits up to `within` for a line reading `marker`.
    fn await_line(&self, marker: &str, within: Duration) {
        let deadline = Instant::now() + within;

        loop {
            let left = deadline.saturating_duration_since(Instant::now());

            match self.lines.recv_timeout(left) {
                Ok(line) if line.trim_end() == marker => return,
                Ok(_) => {}
                Err(_) => panic!("no {marker} line on stderr within {within:?}"),
            }
        }
    }
}

/// Reads stderr until the script's `READY` line, then keeps draining it on a
/// thread so the script never blocks on a full pipe, forwarding each later line.
fn await_ready(child: &mut Child, stderr: ChildStderr) -> Stderr {
    let (ready, readied) = mpsc::channel();
    let (forward, lines) = mpsc::channel();
    let drain = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let mut before = String::new();

        loop {
            line.clear();

            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = ready.send(Err(before));

                    return Vec::new();
                }
                Ok(_) if line.trim_end() == "READY" => break,
                Ok(_) => before.push_str(&line),
            }
        }

        let _ = ready.send(Ok(()));
        let mut rest = Vec::new();
        let mut line = Vec::new();

        loop {
            line.clear();

            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => return rest,
                Ok(_) => {
                    rest.extend_from_slice(&line);
                    let _ = forward.send(text(&line));
                }
            }
        }
    });

    match readied.recv_timeout(READY_DEADLINE) {
        Ok(Ok(())) => Stderr { lines, drain },
        Ok(Err(before)) => {
            let status = child.wait().expect("reap ripht run");

            panic!("ripht run exited before READY: {status:?}; stderr {before}");
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();

            panic!("ripht run did not print READY within {READY_DEADLINE:?}");
        }
    }
}

/// Sends `signal` to the running `ripht run` and waits for it to exit.
fn signal_and_wait(child: &mut Child, signal: libc::c_int, stderr: Stderr) -> Exited {
    send(child, signal);

    let signalled = Instant::now();
    let status = wait_bounded(child);
    let after_signal = signalled.elapsed();

    Exited {
        status,
        after_signal,
        stderr: stderr.drain.join().expect("stderr reader"),
    }
}

fn send(child: &Child, signal: libc::c_int) {
    let pid = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");

    // SAFETY: `kill` only sends a signal to the child this test spawned and has
    // not yet reaped, so the pid cannot name another process.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "signal ripht run");
}

fn wait_bounded(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + CASE_DEADLINE;

    loop {
        if let Some(status) = child.try_wait().expect("wait for ripht run") {
            return status;
        }

        if Instant::now() >= deadline {
            child.kill().expect("stop the timed-out ripht run");
            child.wait().expect("reap the timed-out ripht run");
            panic!("ripht run exceeded {CASE_DEADLINE:?}");
        }

        thread::sleep(Duration::from_millis(10));
    }
}

fn open_file_flags(fd: &impl AsRawFd) -> io::Result<i32> {
    // SAFETY: F_GETFL only reads the open-file flags of a descriptor `fd` keeps open
    // for the duration of the call; it touches no memory.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };

    if flags < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(flags)
}

fn fill_pipe(fd: &impl AsRawFd) {
    let flags = open_file_flags(fd).expect("read pipe flags");

    // SAFETY: F_SETFL changes only the open-file flags for the pipe end `fd`
    // keeps alive throughout this function.
    assert_eq!(
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0,
        "make the pipe non-blocking"
    );

    let bytes = [b'x'; 4096];
    loop {
        // SAFETY: `fd` remains open, and `bytes` is valid for its full length.
        let wrote = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };

        if wrote >= 0 {
            continue;
        }

        let error = io::Error::last_os_error();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "fill stderr pipe");
        break;
    }

    // SAFETY: restore the same open-file flags read above before the writer is
    // inherited by the child.
    assert_eq!(
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags) },
        0,
        "restore the pipe flags"
    );
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Stdout is a pipe the test also holds, so the `O_NONBLOCK` the script's
/// adoption sets on the shared open-file description is visible here.
#[test]
fn a_plain_script_exits_on_the_first_signal_with_flags_restored() {
    let application = application(
        r#"<?php
            ripht_std_stream(1);
            fwrite(STDERR, "READY\n");
            sleep(30);
            echo "finished\n";
        "#,
    );
    let (_reader, writer) = pipe().expect("stdout pipe");
    let held = writer.try_clone().expect("hold the pipe's write end");
    let mut child = ripht_run(application.path())
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let flags = open_file_flags(&held).expect("F_GETFL on the held write end");

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "ripht run did not exit by SIGTERM: {:?}; stderr {}",
        exited.status,
        text(&exited.stderr)
    );
    assert!(
        exited.after_signal < FORCED_EXIT_BOUND,
        "exit took {:?}",
        exited.after_signal
    );
    assert_eq!(
        flags & libc::O_NONBLOCK,
        0,
        "stdout's open-file description is still non-blocking after the signal"
    );
}

#[test]
fn a_busy_loop_under_sigterm_exits_within_the_bound() {
    let application = application(
        r#"<?php
            fwrite(STDERR, "READY\n");
            while (true) {
            }
        "#,
    );
    let mut child = ripht_run(application.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}",
        exited.status
    );
    assert!(
        exited.after_signal < FORCED_EXIT_BOUND,
        "exit took {:?}",
        exited.after_signal
    );
    assert!(
        !text(&exited.stderr).contains(FORCED_EXIT_NOTICE),
        "a forced exit is silent, as php's signal death is: {:?}",
        text(&exited.stderr)
    );
}

#[test]
fn a_full_unread_stderr_cannot_extend_the_forced_exit_deadline() {
    let application = application(
        r#"<?php
            $signals = ripht_duplex_open('signals')['handle'];
            ripht_fd_arm($signals, true, false);
            ripht_fd_poll(10_000_000_000);
            ripht_fd_read($signals, 4096);
            fwrite(STDOUT, "READY\n");
            while (true) {
            }
        "#,
    );
    let (stderr_reader, stderr_writer) = pipe().expect("stderr pipe");

    fill_pipe(&stderr_writer);

    let mut child = ripht_run(application.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_writer))
        .spawn()
        .expect("ripht run starts");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout pipe"));
    let mut ready = String::new();

    stdout.read_line(&mut ready).expect("read READY");
    assert_eq!(ready, "READY\n");

    send(&child, libc::SIGTERM);
    let signalled = Instant::now();
    let status = wait_bounded(&mut child);
    let after_signal = signalled.elapsed();

    drop(stderr_reader);

    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
    assert!(
        after_signal < Duration::from_millis(1900) + FORCED_EXIT_BOUND,
        "full stderr extended the forced exit to {after_signal:?}"
    );
}

/// Stdin is a pty slave the test also holds; the script adopts it, which makes
/// the terminal's open-file description non-blocking until the floor restores it.
#[test]
fn a_pty_is_blocking_again_after_a_forced_signal_exit() {
    let application = application(
        r#"<?php
            ripht_std_stream(0);
            fwrite(STDERR, "READY\n");
            while (true) {
            }
        "#,
    );
    let pty = openpty(None, None).expect("open a pty");
    let slave: OwnedFd = pty.slave;
    let mut child = ripht_run(application.path())
        .stdin(Stdio::from(
            slave.try_clone().expect("duplicate the pty slave"),
        ))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let flags = open_file_flags(&slave).expect("F_GETFL on the pty slave");

    drop(pty.master);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}",
        exited.status
    );
    assert_eq!(
        flags & libc::O_NONBLOCK,
        0,
        "the terminal is still non-blocking after a forced exit"
    );
}

#[test]
fn a_script_pcntl_handler_owns_sigterm() {
    let application = application(
        r#"<?php
            pcntl_async_signals(true);
            pcntl_signal(SIGTERM, function (): void {
                exit(7);
            });
            fwrite(STDERR, "READY\n");
            while (true) {
                usleep(1000);
            }
        "#,
    );
    let mut child = ripht_run(application.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);

    assert_eq!(
        exited.status.code(),
        Some(7),
        "the script's handler chose the exit: {:?}; stderr {}",
        exited.status,
        text(&exited.stderr)
    );
    assert!(
        !text(&exited.stderr).contains(FORCED_EXIT_NOTICE),
        "ripht observed a signal the script owns: {}",
        text(&exited.stderr)
    );
}

#[test]
fn an_exec_child_gets_default_sigint() {
    let application = application(
        r#"<?php
            echo exec("sh -c 'kill -INT $$; echo survived'");
        "#,
    );
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert!(
        output.status.success(),
        "{:?}; stderr {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        "",
        "the child survived its own SIGINT"
    );
}

#[test]
fn a_pcntl_fork_child_signal_does_not_force_the_parent() {
    let application = application(
        r#"<?php
            $pid = pcntl_fork();
            if ($pid === 0) {
                posix_kill(posix_getpid(), SIGINT);
                sleep(5);
                exit(0);
            }
            pcntl_waitpid($pid, $status);
            usleep(200000);
            echo pcntl_wifsignaled($status) ? 'child-signalled:' . pcntl_wtermsig($status) : 'child-exited';
            echo "\nparent-done";
        "#,
    );
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert_eq!(
        output.status.code(),
        Some(0),
        "the parent was forced out: {:?}; stderr {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        format!("child-signalled:{}\nparent-done", libc::SIGINT)
    );
}

/// Opens the `"signals"` endpoint, reads its `subscribed` frame, and prints
/// `READY`; `$signals` is its handle.
const SUBSCRIBE: &str = r#"<?php
    $signals = ripht_duplex_open('signals')['handle'];
    ripht_fd_arm($signals, true, false);
    ripht_fd_poll(10_000_000_000);
    ripht_fd_read($signals, 4096);
    fwrite(STDERR, "READY\n");
"#;

fn subscribed(rest: &str) -> TempDir {
    application(&format!("{SUBSCRIBE}{rest}"))
}

fn spawn_quiet_stdout(application: &Path) -> (Child, thread::JoinHandle<Vec<u8>>) {
    let mut child = ripht_run(application)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let stdout = thread::spawn(move || {
        let mut bytes = Vec::new();

        let _ = stdout.read_to_end(&mut bytes);

        bytes
    });

    (child, stdout)
}

/// The subscriber reads the frame and returns normally; the exit is still the
/// signal's, and nothing is forced.
#[test]
fn a_subscriber_reads_the_frame_and_the_run_exits_by_the_signal() {
    let application = subscribed(
        r#"
        ripht_fd_poll(10_000_000_000);
        $frame = ripht_fd_read($signals, 4096)['data'];
        echo substr($frame, 4);
        "#,
    );
    let (mut child, stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let stdout = stdout.join().expect("stdout reader");

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {}",
        exited.status,
        text(&exited.stderr)
    );
    assert_eq!(text(&stdout), r#"{"kind":"signal","signal":"terminate"}"#);
    assert!(
        !text(&exited.stderr).contains(FORCED_EXIT_NOTICE),
        "a cooperative exit was forced: {}",
        text(&exited.stderr)
    );
}

#[test]
fn a_subscriber_that_ignores_the_frame_is_forced_after_the_bound() {
    let application = subscribed("while (true) {}\n");
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let exited = signal_and_wait(&mut child, libc::SIGINT, stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGINT),
        "{:?}",
        exited.status
    );
    assert!(
        exited.after_signal >= Duration::from_millis(1900),
        "forced before the bound: {:?}",
        exited.after_signal
    );
    assert!(
        exited.after_signal < Duration::from_millis(1900) + FORCED_EXIT_BOUND,
        "exit took {:?}",
        exited.after_signal
    );
    assert!(
        !text(&exited.stderr).contains(FORCED_EXIT_NOTICE),
        "{:?}",
        text(&exited.stderr)
    );
}

#[test]
fn a_second_signal_forces_at_once() {
    let application = subscribed("while (true) {}\n");
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    send(&child, libc::SIGTERM);
    thread::sleep(Duration::from_millis(200));

    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}",
        exited.status
    );
    assert!(
        exited.after_signal < Duration::from_millis(1500),
        "the second signal waited for the bound: {:?}",
        exited.after_signal
    );
}

/// A script whose `pcntl_signal` handlers own both signals gets a subscription
/// that ends at once.
#[test]
fn a_script_owning_both_signals_reads_end_of_file_from_the_endpoint() {
    let application = application(
        r#"<?php
            pcntl_signal(SIGINT, function (): void {});
            pcntl_signal(SIGTERM, function (): void {});
            $signals = ripht_duplex_open('signals')['handle'];
            ripht_fd_arm($signals, true, false);
            $started = hrtime(true);
            ripht_fd_poll(5_000_000_000);
            echo json_encode([
                'data' => ripht_fd_read($signals, 4096)['data'] ?? null,
                'waited_ms' => intdiv(hrtime(true) - $started, 1_000_000),
            ]);
        "#,
    );
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout is not JSON ({error}): {}; stderr {}",
                text(&output.stdout),
                text(&output.stderr)
            )
        });

    assert!(output.status.success(), "{:?}; {report}", output.status);
    assert_eq!(report["data"], "", "the subscription did not end: {report}");
    assert!(
        report["waited_ms"]
            .as_i64()
            .is_some_and(|waited| waited < 1000),
        "{report}"
    );
}

/// Opens `"signals"`, waits up to three seconds for it, and prints what arrived
/// and how long the wait took, as JSON.
const PROBE_SUBSCRIPTION: &str = r#"
    $opened = ripht_duplex_open('signals');
    if (($opened['ok'] ?? false) !== true) {
        echo json_encode(['opened' => $opened]);
    } else {
        ripht_fd_arm($opened['handle'], true, false);
        $started = hrtime(true);
        ripht_fd_poll(3_000_000_000);
        echo json_encode([
            'data' => ripht_fd_read($opened['handle'], 4096)['data'] ?? null,
            'waited_ms' => intdiv(hrtime(true) - $started, 1_000_000),
        ]);
    }
"#;

/// The subscription a child saw: it ended at once, or was never opened.
fn assert_no_live_subscription(report: &serde_json::Value) {
    if report["opened"].is_object() {
        assert_eq!(report["opened"]["reason"], "unknown_endpoint", "{report}");

        return;
    }

    assert_eq!(
        report["data"], "",
        "the child's subscription stayed open: {report}"
    );
    assert!(
        report["waited_ms"]
            .as_i64()
            .is_some_and(|waited| waited < 1000),
        "{report}"
    );
}

fn json_line(stdout: &[u8], prefix: &str) -> serde_json::Value {
    let text = text(stdout);
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no {prefix} line in {text:?}"));

    serde_json::from_str(line)
        .unwrap_or_else(|error| panic!("{prefix} is not JSON ({error}): {line}"))
}

#[test]
fn a_pcntl_fork_child_gets_no_live_signal_subscription() {
    let application = application(&format!(
        r#"<?php
            $pid = pcntl_fork();
            if ($pid === 0) {{
                echo "CHILD:";
                {PROBE_SUBSCRIPTION}
                echo "\n";
                exit(0);
            }}
            pcntl_waitpid($pid, $status);
            echo "PARENT:" . pcntl_wexitstatus($status) . "\n";
        "#
    ));
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert!(
        output.status.success(),
        "{:?}; stderr {}",
        output.status,
        text(&output.stderr)
    );
    assert_no_live_subscription(&json_line(&output.stdout, "CHILD:"));
    assert!(
        text(&output.stdout).contains("PARENT:0"),
        "{}",
        text(&output.stdout)
    );
}

#[test]
fn a_process_run_child_gets_no_live_signal_subscription() {
    let application = application(
        r#"<?php
            $run = ripht_process_run();
            if (($run['ok'] ?? false) !== true) {
                echo "PARENT:" . json_encode($run) . "\n";
                return;
            }
            pcntl_waitpid($run['pid'], $status);
            echo "PARENT:" . pcntl_wexitstatus($status) . "\n";
        "#,
    );

    fs::create_dir(application.path().join("vendor")).expect("create vendor");
    fs::write(application.path().join("composer.json"), "{}").expect("write composer.json");
    fs::write(
        application.path().join("vendor/autoload.php"),
        format!(
            r#"<?php
                namespace Ripht\Runtime;

                final class ForkChild
                {{
                    public static function main(): int
                    {{
                        echo "CHILD:";
                        {PROBE_SUBSCRIPTION}
                        echo "\n";

                        return 0;
                    }}
                }}
            "#
        ),
    )
    .expect("write vendor/autoload.php");

    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert!(
        output.status.success(),
        "{:?}; stderr {}",
        output.status,
        text(&output.stderr)
    );
    assert!(
        text(&output.stdout).contains("PARENT:0"),
        "the fork child failed: {}; stderr {}",
        text(&output.stdout),
        text(&output.stderr)
    );
    assert_no_live_subscription(&json_line(&output.stdout, "CHILD:"));
}

/// The repository's `Ripht\` library sources.
fn ripht_php_sources() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../php/ripht-php/src")
        .canonicalize()
        .expect("the ripht-php sources exist")
}

/// `text` as a single-quoted PHP string literal.
fn php_string(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// An application whose `main.php` runs `body` with the `Ripht\` library loaded:
/// a hand-written `vendor/autoload.php` maps the namespace onto the repository's
/// sources, so no Composer install is involved.
fn runtime_application(body: &str) -> TempDir {
    let root = application(&format!(
        "<?php\nrequire __DIR__ . '/vendor/autoload.php';\n{body}"
    ));
    let sources = ripht_php_sources();
    let sources = sources
        .to_str()
        .expect("the ripht-php sources path is UTF-8");

    fs::create_dir(root.path().join("vendor")).expect("create vendor");
    fs::write(
        root.path().join("vendor/autoload.php"),
        format!(
            r#"<?php
                spl_autoload_register(static function (string $class): void {{
                    if (str_starts_with($class, 'Ripht\\')) {{
                        require {} . '/' . str_replace('\\', '/', substr($class, 6)) . '.php';
                    }}
                }});
            "#,
            php_string(sources)
        ),
    )
    .expect("write vendor/autoload.php");

    root
}

/// The line a forced exit writes, whichever signal forced it.
const FORCED_EXIT_LINE: &str = "exiting without PHP shutdown";

/// A child parked on a 30 s timer whose `onReap` prints `REAPED`, under a main
/// parked on its own 30 s timer.
const PARKED_CHILD_WITH_REAP: &str = r#"
    new Ripht\Runtime\Runtime()->run(static function (Ripht\Contract\Context $c): void {
        $c->spawn(static function (Ripht\Contract\Context $child): void {
            $child->onReap(static function (): void {
                fwrite(STDERR, "REAPED\n");
            });
            Ripht\Time::sleep(30.0);
        });
        Ripht\Time::sleep(0.01);
        fwrite(STDERR, "READY\n");
        Ripht\Time::sleep(30.0);
    });
"#;

/// Signals a Runtime whose child registered `onReap`, and checks the run
/// unwound cooperatively and exited by the signal.
fn assert_cooperative_unwind(signal: libc::c_int) {
    let application = runtime_application(PARKED_CHILD_WITH_REAP);
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);

    let exited = signal_and_wait(&mut child, signal, stderr);
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(signal),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        exited.after_signal < Duration::from_secs(2),
        "exit took {:?}",
        exited.after_signal
    );
    assert!(
        stderr.lines().any(|line| line == "REAPED"),
        "the child's onReap did not run: {stderr}"
    );
    assert!(
        !stderr.contains(FORCED_EXIT_LINE),
        "a cooperative exit was forced: {stderr}"
    );
}

#[test]
fn sigterm_cancels_the_runtime_and_exits_by_the_signal_after_on_reap() {
    assert_cooperative_unwind(libc::SIGTERM);
}

#[test]
fn sigint_exits_by_sigint_after_the_same_unwind() {
    assert_cooperative_unwind(libc::SIGINT);
}

/// Stdout is a pipe the test also holds; the script adopts it before the
/// Runtime parks, and the cooperative exit leaves it blocking again.
#[test]
fn std_flags_are_blocking_after_a_cooperative_signal_exit() {
    let application =
        runtime_application(&format!("ripht_std_stream(1);\n{PARKED_CHILD_WITH_REAP}"));
    let (_reader, writer) = pipe().expect("stdout pipe");
    let held = writer.try_clone().expect("hold the pipe's write end");
    let mut child = ripht_run(application.path())
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);

    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let flags = open_file_flags(&held).expect("F_GETFL on the held write end");
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        !stderr.contains(FORCED_EXIT_LINE),
        "the exit was forced: {stderr}"
    );
    assert_eq!(
        flags & libc::O_NONBLOCK,
        0,
        "stdout's open-file description is still non-blocking after a cooperative exit"
    );
}

/// The Runtime is subscribed, but its main never yields to the loop, so the
/// frame is never read and the bound forces the exit.
#[test]
fn a_runtime_busy_loop_is_forced_within_the_bound() {
    let application = runtime_application(
        r#"
        ripht_std_stream(1);
        new Ripht\Runtime\Runtime()->run(static function (): void {
            fwrite(STDERR, "READY\n");
            while (true) {
            }
        });
        "#,
    );
    let (_reader, writer) = pipe().expect("stdout pipe");
    let held = writer.try_clone().expect("hold the pipe's write end");
    let mut child = ripht_run(application.path())
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);

    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let flags = open_file_flags(&held).expect("F_GETFL on the held write end");
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        exited.after_signal >= Duration::from_millis(1900),
        "forced before the bound, so the Runtime never subscribed: {:?}",
        exited.after_signal
    );
    assert!(
        exited.after_signal < Duration::from_millis(1900) + FORCED_EXIT_BOUND,
        "exit took {:?}",
        exited.after_signal
    );
    // php ends silently on the signal, and so does a forced exit.
    assert!(!stderr.contains(FORCED_EXIT_LINE), "{stderr}");
    assert_eq!(
        flags & libc::O_NONBLOCK,
        0,
        "stdout's open-file description is still non-blocking after a forced exit"
    );
}

/// The first SIGINT cancels the Runtime into a child's `onReap` that keeps
/// PHP busy for ten seconds; the second forces the exit at once.
#[test]
fn a_second_signal_forces_at_once_through_the_runtime() {
    let application = runtime_application(
        r#"
        new Ripht\Runtime\Runtime()->run(static function (Ripht\Contract\Context $c): void {
            $c->spawn(static function (Ripht\Contract\Context $child): void {
                $child->onReap(static function (): void {
                    fwrite(STDERR, "REAPING\n");
                    $until = hrtime(true) + 10_000_000_000;
                    while (hrtime(true) < $until) {
                        usleep(1_000);
                    }
                });
                Ripht\Time::sleep(30.0);
            });
            Ripht\Time::sleep(0.01);
            fwrite(STDERR, "READY\n");
            Ripht\Time::sleep(30.0);
        });
        "#,
    );
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);

    send(&child, libc::SIGINT);
    stderr.await_line("REAPING", Duration::from_secs(1));

    let exited = signal_and_wait(&mut child, libc::SIGINT, stderr);
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGINT),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        exited.after_signal < Duration::from_secs(1),
        "the second signal waited on the reap hook: {:?}",
        exited.after_signal
    );
    // php ends silently on the signal, and so does a forced exit.
    assert!(!stderr.contains(FORCED_EXIT_LINE), "{stderr}");
}

/// A root that holds with `Context::awaitCancel` under a child that holds too, both with
/// `onReap` hooks that print their own name, so a test reads the order they ran in.
const HOLDING_ROOT_AND_CHILD: &str = r#"
    new Ripht\Runtime\Runtime()->run(static function (Ripht\Contract\Context $c): void {
        $scheduler = Ripht\Runtime\Scheduler::current();
        $c->onReap(static function () use ($scheduler): void {
            fwrite(STDERR, "REAPED:root\n");
            fwrite(STDERR, "WAITS:" . $scheduler->diagnostics()->waits . "\n");
        });
        $c->spawn(static function (Ripht\Contract\Context $child): void {
            $child->onReap(static function (): void {
                fwrite(STDERR, "REAPED:child\n");
            });
            $child->awaitCancel();
        });
        Ripht\Time::sleep(0.01);
        fwrite(STDERR, "READY\n");
        $c->awaitCancel();
    });
"#;

/// Runs [`HOLDING_ROOT_AND_CHILD`], lets the hold sit for `idle`, signals it, and
/// returns what it exited with.
fn signal_a_hold(signal: libc::c_int, idle: Duration) -> Exited {
    let application = runtime_application(HOLDING_ROOT_AND_CHILD);
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);

    thread::sleep(idle);

    signal_and_wait(&mut child, signal, stderr)
}

fn assert_hold_unwound(exited: &Exited, signal: libc::c_int) {
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(signal),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        exited.after_signal < Duration::from_secs(2),
        "exit took {:?}",
        exited.after_signal
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.starts_with("REAPED:"))
            .collect::<Vec<_>>(),
        ["REAPED:child", "REAPED:root"],
        "every stop hook runs once, the child's before the root's: {stderr}"
    );
    assert!(
        !stderr.contains(FORCED_EXIT_LINE),
        "a cooperative exit was forced: {stderr}"
    );
}

/// The loop turns that waited between entering the hold and the root's `onReap`.
fn waits(exited: &Exited) -> u32 {
    text(&exited.stderr)
        .lines()
        .find_map(|line| line.strip_prefix("WAITS:"))
        .and_then(|count| count.trim().parse().ok())
        .expect("the root's onReap printed its WAITS line")
}

#[test]
fn sigterm_ends_a_hold_by_the_signal_after_every_stop_hook() {
    assert_hold_unwound(
        &signal_a_hold(libc::SIGTERM, Duration::from_millis(100)),
        libc::SIGTERM,
    );
}

#[test]
fn sigint_ends_a_hold_by_the_signal_after_every_stop_hook() {
    assert_hold_unwound(
        &signal_a_hold(libc::SIGINT, Duration::from_millis(100)),
        libc::SIGINT,
    );
}

/// Two seconds of hold: a timer used as a keep-alive would turn the loop every time
/// it fired; the hold blocks once and the signal is the only other turn.
#[test]
fn an_idle_hold_does_not_turn_the_loop() {
    let exited = signal_a_hold(libc::SIGTERM, Duration::from_secs(2));

    assert_hold_unwound(&exited, libc::SIGTERM);
    assert!(
        waits(&exited) <= 4,
        "the loop waited {} times across a two second hold",
        waits(&exited)
    );
}

/// The first SIGTERM unwinds into a stop hook that keeps PHP busy; the second signal
/// forces the exit at once, as it does for a run that is not holding.
#[test]
fn a_second_signal_forces_a_hold_at_once() {
    let application = runtime_application(
        r#"
        new Ripht\Runtime\Runtime()->run(static function (Ripht\Contract\Context $c): void {
            $c->spawn(static function (Ripht\Contract\Context $child): void {
                $child->onReap(static function (): void {
                    fwrite(STDERR, "REAPING\n");
                    $until = hrtime(true) + 10_000_000_000;
                    while (hrtime(true) < $until) {
                        usleep(1_000);
                    }
                });
                $child->awaitCancel();
            });
            Ripht\Time::sleep(0.01);
            fwrite(STDERR, "READY\n");
            $c->awaitCancel();
        });
        "#,
    );
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);

    send(&child, libc::SIGTERM);
    stderr.await_line("REAPING", Duration::from_secs(1));

    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        exited.after_signal < Duration::from_secs(1),
        "the second signal waited on the stop hook: {:?}",
        exited.after_signal
    );
    // php ends silently on the signal, and so does a forced exit.
    assert!(!stderr.contains(FORCED_EXIT_LINE), "{stderr}");
}

/// A signal from another process lands anywhere relative to the hold: before the
/// fiber parks, between registering the park and blocking, or while blocked. Every
/// one must release it.
#[test]
fn a_sigterm_at_any_moment_releases_the_hold() {
    let application = runtime_application(
        r#"
        new Ripht\Runtime\Runtime()->run(static function (Ripht\Contract\Context $c): void {
            fwrite(STDERR, "READY\n");
            $c->awaitCancel();
        });
        "#,
    );
    let mut state = 0x2545_f491_u32;

    for round in 0..40 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let delay = Duration::from_micros(u64::from(state >> 16) % 40_000);
        let (mut child, _stdout) = spawn_quiet_stdout(application.path());
        let stderr = child.stderr.take().expect("stderr pipe");
        let stderr = await_ready(&mut child, stderr);

        thread::sleep(delay);

        let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
        let stderr = text(&exited.stderr);

        assert_eq!(
            exited.status.signal(),
            Some(libc::SIGTERM),
            "round {round}, delay {delay:?}: {:?}; stderr {stderr}",
            exited.status
        );
        assert!(
            exited.after_signal < Duration::from_secs(2),
            "round {round}, delay {delay:?}: exit took {:?}",
            exited.after_signal
        );
        assert!(
            !stderr.contains(FORCED_EXIT_LINE),
            "round {round}, delay {delay:?}: forced: {stderr}"
        );
    }
}

/// `ripht_fd_poll` is not clamped to `max_execution_time`. Where PHP arms the limit
/// against wall-clock time (Apple Silicon) its timer keeps counting while the loop blocks,
/// so a script that sets a limit has its hold ended by PHP's fatal error, exit 124, with no
/// stop hook run; elsewhere PHP counts CPU time, which a held request does not use. A host
/// that runs a daemon hold leaves the limit 0.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn a_time_limit_ends_a_hold_by_exit_124() {
    let application = runtime_application(
        r#"
        set_time_limit(2);
        new Ripht\Runtime\Runtime()->run(static function (Ripht\Contract\Context $c): void {
            $c->onReap(static function (): void {
                fwrite(STDERR, "REAPED:root\n");
            });
            fwrite(STDERR, "READY\n");
            $c->awaitCancel();
        });
        "#,
    );
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);
    let started = Instant::now();
    let status = wait_bounded(&mut child);
    let elapsed = started.elapsed();
    let stderr = text(&stderr.drain.join().expect("stderr reader"));

    assert_eq!(status.code(), Some(124), "{status:?}; stderr {stderr}");
    assert!(
        elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(12),
        "the hold ended after {elapsed:?}"
    );
    assert!(
        !stderr.contains("REAPED:root"),
        "a stop hook ran after the fatal error: {stderr}"
    );
}

/// A SIGINT the process inherited as ignored stays ignored, as `php` leaves it:
/// a shell starts a background job that way.
#[test]
fn an_inherited_ignored_sigint_stays_ignored() {
    use std::os::unix::process::CommandExt;

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ripht"));
    command
        .args(["run", "-n", "-r", "usleep(600000); echo 'survived';"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // SAFETY: `signal` is async-signal-safe and touches only the child's own
    // disposition, between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            Ok(())
        });
    }
    let child = command.spawn().expect("ripht run starts");
    std::thread::sleep(Duration::from_millis(200));
    // SAFETY: signals the exact child spawned above.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    let output = child.wait_with_output().expect("ripht run ends");

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"survived");
}
