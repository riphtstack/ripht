//! `ripht run` under SIGINT and SIGTERM: a script that does not take the signal
//! exits by it at once, with the standard descriptors blocking again; a script
//! that takes it with `pcntl_signal` keeps it; processes the script starts keep
//! the default dispositions. A subscriber to the `"signals"` endpoint can
//! clean up after reading the first signal. The process still exits by the
//! signal. A second signal or an expired cleanup deadline forces the exit.
//!
//! Each case waits for the script to print `READY` on stderr before signaling,
//! so the signal lands while PHP runs. A process that exits by a signal shows
//! it as `ExitStatus::signal()`, the way a shell reports `128 + n`.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::fs;
use std::io::{self, BufRead, BufReader, Read, pipe};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::pty::openpty;
use support::{exit_within, isolated_command};
use tempfile::TempDir;

const CASE_DEADLINE: Duration = Duration::from_secs(30);

/// How long a script may take to print `READY`.
const READY_DEADLINE: Duration = Duration::from_secs(20);

/// How long `ripht run` may take to exit once it received a signal PHP does not
/// handle: the forced exit's handler join plus scheduling slack.
const FORCED_EXIT_BOUND: Duration = Duration::from_secs(10);

/// The same for an exit that does not wait out the 1.9 s a handler may take.
const UNFORCED_EXIT_BOUND: Duration = Duration::from_millis(1500);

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
    ripht_run_with(&[], application)
}

fn ripht_run_with(options: &[&str], application: &Path) -> Command {
    let mut command = isolated_command(
        env!("CARGO_BIN_EXE_ripht"),
        &application.join(".ripht-test-home"),
    );

    command
        .arg("run")
        .args(options)
        .arg(application.join("main.php"));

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

    let signaled = Instant::now();
    let status = exit_within(child, CASE_DEADLINE);
    let after_signal = signaled.elapsed();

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
fn a_script_waiting_for_a_reader_exits_on_ctrl_c() {
    let application = application(
        r#"<?php
            ripht_std_stream(1);
            fwrite(STDERR, "READY\n");
            echo str_repeat('x', 1 << 20);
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
    let mut full = [PollFd::new(held.as_fd(), PollFlags::POLLOUT)];
    while poll(&mut full, PollTimeout::ZERO).expect("poll the pipe") == 1 {
        thread::sleep(Duration::from_millis(1));
    }
    let exited = signal_and_wait(&mut child, libc::SIGINT, stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGINT),
        "{:?}",
        exited.status
    );
    assert!(
        exited.after_signal < UNFORCED_EXIT_BOUND,
        "exit took {:?}",
        exited.after_signal
    );
}

#[test]
fn a_busy_loop_under_sigterm_exits_at_once() {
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
        exited.after_signal < UNFORCED_EXIT_BOUND,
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
    let (sender, readied) = mpsc::channel();

    thread::spawn(move || {
        let mut ready = String::new();
        let _ = stdout.read_line(&mut ready);
        let _ = sender.send((ready, stdout));
    });

    let Ok((ready, _stdout)) = readied.recv_timeout(READY_DEADLINE) else {
        let _ = child.kill();
        let _ = child.wait();

        panic!("ripht run did not print READY within {READY_DEADLINE:?}");
    };

    assert_eq!(ready, "READY\n");

    send(&child, libc::SIGTERM);
    let signaled = Instant::now();
    let status = exit_within(&mut child, CASE_DEADLINE);
    let after_signal = signaled.elapsed();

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

/// Each `SIGTERM` the script sends while it blocks the signal waits for the
/// script's own thread, so its handler runs only once the script unblocks it.
#[test]
fn a_blocked_sigterm_stays_pending_until_the_script_unblocks_it() {
    let application = application(
        r#"<?php
            $handled = 0;
            $early = 0;
            pcntl_signal(SIGTERM, function () use (&$handled): void {
                $handled++;
            });
            for ($sent = 1; $sent <= 200; $sent++) {
                pcntl_sigprocmask(SIG_BLOCK, [SIGTERM]);
                posix_kill(posix_getpid(), SIGTERM);
                usleep(500);
                $before = $handled;
                pcntl_signal_dispatch();
                $early += $handled - $before;
                pcntl_sigprocmask(SIG_UNBLOCK, [SIGTERM]);
                pcntl_signal_dispatch();
            }
            echo "handled=$handled early=$early";
        "#,
    );
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert_eq!(
        text(&output.stdout),
        "handled=200 early=0",
        "{:?}; stderr {}",
        output.status,
        text(&output.stderr)
    );
}

/// A SIGTERM that arrives while a script without a handler blocks it stops
/// `ripht run` only once the script unblocks it, as plain php leaves it pending.
#[test]
fn a_stop_signal_the_script_blocks_waits_for_its_unblock() {
    let application = application(
        r#"<?php
            pcntl_sigprocmask(SIG_BLOCK, [SIGTERM]);
            fwrite(STDERR, "READY\n");
            usleep(500000);
            fwrite(STDERR, "unblocking\n");
            pcntl_sigprocmask(SIG_UNBLOCK, [SIGTERM]);
            sleep(30);
            fwrite(STDERR, "finished\n");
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
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        stderr.starts_with("unblocking\n") && !stderr.contains("finished"),
        "the stop came before the unblock or after the sleep: {stderr}"
    );
}

/// The kernel gives a signal sent to the process to any thread that does not
/// block it, so every thread but the script's own must block both.
#[cfg(target_os = "linux")]
#[test]
fn only_the_scripts_thread_accepts_sigint_and_sigterm() {
    let application = application(
        r#"<?php
            ripht_duplex_open('signals');
            function threads(): array {
                $threads = [];
                foreach (glob('/proc/self/task/*/status') as $status) {
                    $fields = file_get_contents($status);
                    preg_match('/^Name:\s*(.+)$/m', $fields, $name);
                    preg_match('/^Pid:\s*(\d+)$/m', $fields, $tid);
                    preg_match('/^SigBlk:\s*(\w+)$/m', $fields, $blocked);
                    if ((int) $tid[1] !== getmypid()) {
                        $threads[] = "$name[1] $blocked[1]";
                    }
                }

                return $threads;
            }
            // A new thread names itself once it runs, after it shows up in /proc.
            $deadline = hrtime(true) + 2_000_000_000;
            while (!preg_grep('/^ripht-signals /', $threads = threads()) && hrtime(true) < $deadline) {
                usleep(10_000);
            }
            foreach ($threads as $thread) {
                echo "$thread\n";
            }
        "#,
    );
    let output = ripht_run(application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");
    let stdout = text(&output.stdout);
    let threads: Vec<(&str, u64)> = stdout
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

    assert!(
        threads.iter().any(|(name, _)| *name == "ripht-signals") && threads.len() == 2,
        "the watcher and the subscriber run: {stdout}; stderr {}",
        text(&output.stderr)
    );
    assert!(accepting.is_empty(), "{accepting:?} accept a stop signal");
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
            echo pcntl_wifsignaled($status) ? 'child-signaled:' . pcntl_wtermsig($status) : 'child-exited';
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
        format!("child-signaled:{}\nparent-done", libc::SIGINT)
    );
}

// Consume the subscription acknowledgement before the test sends a signal.
const OPEN_SIGNAL_ENDPOINT: &str = r#"<?php
    declare(strict_types=1);

    $signals = ripht_duplex_open('signals')['handle'];
    ripht_fd_arm($signals, readable: true, writable: false);
    ripht_fd_poll(10_000_000_000);
    ripht_fd_read($signals, 4096);
"#;

fn subscribed(rest: &str) -> TempDir {
    signal_fixture("", rest)
}

fn signal_fixture(setup: &str, body: &str) -> TempDir {
    application(&format!(
        "{OPEN_SIGNAL_ENDPOINT}\n{setup}\nfwrite(STDERR, \"READY\\n\");\n{body}"
    ))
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
            ripht_fd_poll(20_000_000_000);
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
            .is_some_and(|waited| waited < 10_000),
        "{report}"
    );
}

/// Opens `"signals"`, waits up to 20 seconds for it, and prints what arrived
/// and how long the wait took, as JSON.
const PROBE_SUBSCRIPTION: &str = r#"
    $opened = ripht_duplex_open('signals');
    if (($opened['ok'] ?? false) !== true) {
        echo json_encode(['opened' => $opened]);
    } else {
        ripht_fd_arm($opened['handle'], true, false);
        $started = hrtime(true);
        ripht_fd_poll(20_000_000_000);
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
            .is_some_and(|waited| waited < 10_000),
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
                namespace TestChild;

                final class Entry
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

    let options = ["--child-entry", "TestChild\\Entry::main"];
    let output = ripht_run_with(&options, application.path())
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
        "the PHP child failed: {}; stderr {}",
        text(&output.stdout),
        text(&output.stderr)
    );
    assert_no_live_subscription(&json_line(&output.stdout, "CHILD:"));
}

/// A child under `ripht run` has no host to leave a stop to.
#[test]
fn a_process_run_child_ends_on_the_first_signal() {
    let application = application(
        r#"<?php
            declare(strict_types=1);

            foreach ([SIGINT, SIGTERM] as $signal) {
                $run = ripht_process_run();
                ripht_fd_read($run['handle'], 1);
                posix_kill($run['pid'], $signal);
                echo json_encode(ripht_process_reap($run['pid']));
            }
        "#,
    );

    fs::create_dir(application.path().join("vendor")).expect("create vendor");
    fs::write(application.path().join("composer.json"), "{}").expect("write composer.json");
    fs::write(
        application.path().join("vendor/autoload.php"),
        r#"<?php
            final class Waiting
            {
                public static function main(): int
                {
                    ripht_fd_write((int) getenv('RIPHT_CHILD_HANDLE'), 'r');
                    sleep(10);

                    return 0;
                }
            }
        "#,
    )
    .expect("write vendor/autoload.php");

    let output = ripht_run_with(&["--child-entry", "Waiting::main"], application.path())
        .stdin(Stdio::null())
        .output()
        .expect("ripht run runs");

    assert_eq!(
        text(&output.stdout),
        r#"{"ok":true,"signal":2}{"ok":true,"signal":15}"#,
        "stderr {}",
        text(&output.stderr)
    );
}

const WAIT_FOR_SIGNAL: &str = r#"
    function waitForSignal(int $signals, ?int $timeout): int
    {
        $waits = 0;
        do {
            $ready = ripht_fd_poll($timeout);
            ++$waits;
            if ($ready['ok'] !== true) {
                throw new RuntimeException('Signal poll failed');
            }
        } while ($ready['events'] === []);

        $read = ripht_fd_read($signals, 4096);
        $frameHeaderLength = 4;
        $frame = json_decode(substr($read['data'], $frameHeaderLength), associative: true);
        if (($frame['kind'] ?? null) !== 'signal') {
            throw new RuntimeException('Expected a signal frame');
        }

        return $waits;
    }
"#;

fn cancellation_fixture(timeout: &str, setup: &str, cleanup: &str) -> TempDir {
    signal_fixture(
        &format!("{WAIT_FOR_SIGNAL}{setup}"),
        &format!(
            r#"
            $child = new Fiber(static function (): void {{
                try {{
                    Fiber::suspend();
                }} finally {{
                    {cleanup}
                }}
            }});
            $child->start();
            $waits = waitForSignal($signals, {timeout});
            $child->resume();
            fwrite(STDERR, "CLEANUP:root\n");
            fwrite(STDERR, "WAITS:{{$waits}}\n");
            "#
        ),
    )
}

const CHILD_CLEANUP: &str = r#"fwrite(STDERR, "CLEANUP:child\n");"#;
const TIMED_WAIT: &str = "30_000_000_000";

fn signal_fixture_and_wait(application: &Path, signal: libc::c_int, idle: Duration) -> Exited {
    let (mut child, _stdout) = spawn_quiet_stdout(application);
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);

    thread::sleep(idle);

    signal_and_wait(&mut child, signal, stderr)
}

fn assert_cooperative_exit(exited: &Exited, signal: libc::c_int) {
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(signal),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        exited.after_signal < UNFORCED_EXIT_BOUND,
        "exit took {:?}",
        exited.after_signal
    );
    assert!(
        !stderr.contains(FORCED_EXIT_NOTICE),
        "a cooperative exit was forced: {stderr}"
    );
}

fn assert_cleanup_order(exited: &Exited, signal: libc::c_int) {
    assert_cooperative_exit(exited, signal);
    let stderr = text(&exited.stderr);

    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.starts_with("CLEANUP:"))
            .collect::<Vec<_>>(),
        ["CLEANUP:child", "CLEANUP:root"],
        "{stderr}"
    );
}

#[test]
fn sigterm_reaches_a_subscriber_waiting_with_a_timeout() {
    let application = cancellation_fixture(TIMED_WAIT, "", CHILD_CLEANUP);
    let exited = signal_fixture_and_wait(application.path(), libc::SIGTERM, Duration::ZERO);

    assert_cleanup_order(&exited, libc::SIGTERM);
}

#[test]
fn sigint_reaches_a_subscriber_waiting_with_a_timeout() {
    let application = cancellation_fixture(TIMED_WAIT, "", CHILD_CLEANUP);
    let exited = signal_fixture_and_wait(application.path(), libc::SIGINT, Duration::ZERO);

    assert_cleanup_order(&exited, libc::SIGINT);
}

#[test]
fn stdout_is_blocking_after_a_cooperative_signal_exit() {
    let application = cancellation_fixture(TIMED_WAIT, "ripht_std_stream(1);", CHILD_CLEANUP);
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
    assert_ne!(
        open_file_flags(&held).expect("stdout flags") & libc::O_NONBLOCK,
        0
    );

    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);

    assert_cleanup_order(&exited, libc::SIGTERM);
    assert_eq!(
        open_file_flags(&held).expect("stdout flags") & libc::O_NONBLOCK,
        0
    );
}

#[test]
fn a_busy_subscriber_restores_stdout_flags_on_forced_exit() {
    let application = signal_fixture("ripht_std_stream(1);", "while (true) {}");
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
    assert_ne!(
        open_file_flags(&held).expect("stdout flags") & libc::O_NONBLOCK,
        0
    );

    let exited = signal_and_wait(&mut child, libc::SIGTERM, stderr);
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(libc::SIGTERM),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        (Duration::from_millis(1900)..Duration::from_millis(1900) + FORCED_EXIT_BOUND)
            .contains(&exited.after_signal),
        "forced exit took {:?}",
        exited.after_signal
    );
    assert!(!stderr.contains(FORCED_EXIT_NOTICE), "{stderr}");
    assert_eq!(
        open_file_flags(&held).expect("stdout flags") & libc::O_NONBLOCK,
        0
    );
}

fn assert_second_signal_forces_cleanup(timeout: &str, signal: libc::c_int) {
    let application = cancellation_fixture(
        timeout,
        "",
        r#"
        fwrite(STDERR, "CLEANUP:busy\n");
        while (true) {
            usleep(1_000);
        }
    "#,
    );
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);

    send(&child, signal);
    stderr.await_line("CLEANUP:busy", CASE_DEADLINE);
    let exited = signal_and_wait(&mut child, signal, stderr);
    let stderr = text(&exited.stderr);

    assert_eq!(
        exited.status.signal(),
        Some(signal),
        "{:?}; stderr {stderr}",
        exited.status
    );
    assert!(
        exited.after_signal < UNFORCED_EXIT_BOUND,
        "the second signal took {:?}",
        exited.after_signal
    );
    assert!(!stderr.contains("CLEANUP:root"), "{stderr}");
    assert!(!stderr.contains(FORCED_EXIT_NOTICE), "{stderr}");
}

#[test]
fn a_second_signal_interrupts_cleanup_after_a_timed_wait() {
    assert_second_signal_forces_cleanup(TIMED_WAIT, libc::SIGINT);
}

#[test]
fn sigterm_releases_an_indefinite_wait() {
    let application = cancellation_fixture("null", "", CHILD_CLEANUP);
    let exited = signal_fixture_and_wait(
        application.path(),
        libc::SIGTERM,
        Duration::from_millis(100),
    );

    assert_cleanup_order(&exited, libc::SIGTERM);
}

#[test]
fn sigint_releases_an_indefinite_wait() {
    let application = cancellation_fixture("null", "", CHILD_CLEANUP);
    let exited =
        signal_fixture_and_wait(application.path(), libc::SIGINT, Duration::from_millis(100));

    assert_cleanup_order(&exited, libc::SIGINT);
}

#[test]
fn an_idle_indefinite_wait_does_not_poll_repeatedly() {
    let application = cancellation_fixture("null", "", CHILD_CLEANUP);
    let exited = signal_fixture_and_wait(application.path(), libc::SIGTERM, Duration::from_secs(2));

    assert_cleanup_order(&exited, libc::SIGTERM);
    let stderr = text(&exited.stderr);
    let waits: u32 = stderr
        .lines()
        .find_map(|line| line.strip_prefix("WAITS:"))
        .and_then(|count| count.parse().ok())
        .expect("the fixture prints its wait count");

    assert!(
        (1..=4).contains(&waits),
        "{waits} calls across a two second hold"
    );
}

#[test]
fn a_second_signal_interrupts_cleanup_after_an_indefinite_wait() {
    assert_second_signal_forces_cleanup("null", libc::SIGTERM);
}

#[test]
fn a_sigterm_before_or_during_a_wait_reaches_the_subscriber() {
    let application = signal_fixture(
        WAIT_FOR_SIGNAL,
        r#"
        usleep(20_000);
        waitForSignal($signals, null);
        fwrite(STDERR, "RECEIVED\n");
    "#,
    );
    let mut state = 0x2545_f491_u32;

    for round in 0..40 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let delay = Duration::from_micros(u64::from(state >> 16) % 40_000);
        let exited = signal_fixture_and_wait(application.path(), libc::SIGTERM, delay);

        assert_cooperative_exit(&exited, libc::SIGTERM);
        assert!(
            text(&exited.stderr).lines().any(|line| line == "RECEIVED"),
            "round {round}, delay {delay:?}: {}",
            text(&exited.stderr)
        );
    }
}

// Apple Silicon PHP counts wall time even while the native poll blocks.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn a_php_time_limit_ends_an_indefinite_wait_with_phps_error() {
    let application = signal_fixture(
        "set_time_limit(2);",
        r#"
        try {
            ripht_fd_poll(timeout_ns: null);
        } finally {
            fwrite(STDERR, "CLEANUP:root\n");
        }
    "#,
    );
    let started = Instant::now();
    let (mut child, _stdout) = spawn_quiet_stdout(application.path());
    let stderr = child.stderr.take().expect("stderr pipe");
    let stderr = await_ready(&mut child, stderr);

    let status = exit_within(&mut child, CASE_DEADLINE);
    let elapsed = started.elapsed();
    let stderr = text(&stderr.drain.join().expect("stderr reader"));

    assert_eq!(status.code(), Some(255), "{status:?}; stderr {stderr}");
    assert!(
        (Duration::from_secs(2)..Duration::from_secs(12)).contains(&elapsed),
        "{elapsed:?}"
    );
    assert!(!stderr.contains("CLEANUP:root"), "{stderr}");
}

/// A SIGINT the process inherited as ignored stays ignored, as `php` leaves it:
/// a shell starts a background job that way.
#[test]
fn an_inherited_ignored_sigint_stays_ignored() {
    use std::os::unix::process::CommandExt;

    let home = tempfile::tempdir().expect("temporary home");
    let mut command = isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path());
    command
        .args(["run", "-n", "-r"])
        .arg("fwrite(STDERR, \"READY\\n\"); fgets(STDIN); echo 'survived';")
        .stdin(std::process::Stdio::piped())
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
    let mut child = command.spawn().expect("ripht run starts");
    let stderr = child.stderr.take().expect("stderr pipe");
    let _stderr = await_ready(&mut child, stderr);
    send(&child, libc::SIGINT);
    let output = child.wait_with_output().expect("ripht run ends");

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"survived");
}
