//! Native terminal capability, event, and restoration proof.

#![cfg(unix)]

use std::env;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::num::NonZeroUsize;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::libc;
use nix::pty::openpty;
use nix::sys::signal::{Signal, kill, raise};
use nix::sys::termios::{InputFlags, LocalFlags, OutputFlags, SpecialCharacterIndices, tcgetattr};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use ripht_terminal::{
    AttachedTerminalFacts, ColorCapability, ForegroundStatus, KeyboardEnhancementFlags,
    ProcessGroupId, PublishError, RawMode, ReceiveError, TerminalControlError, TerminalEvent,
    TerminalFacts, TerminalInput, TerminalInputConfig, TerminalInputError, TerminalInputModes,
    TerminalInputState, TerminalInputWait, TerminalInputWaker, TerminalKeyCode, TerminalKeyEvent,
    TerminalKeyEventKind, TerminalKeyEventState, TerminalKeyModifiers, TerminalNamedKey,
    TerminalSize, event_feed, inspect_terminal, resolve_color,
};
use rustix::event::{PollFd, PollFlags, poll};
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM, SIGTSTP};
use signal_hook::iterator::Signals;

const DEADLINE: Duration = Duration::from_secs(5);
const FIXTURE_MODE: &str = "RIPHT_TERMINAL_FIXTURE_MODE";

static_assertions::assert_not_impl_any!(TerminalInput: Send, Sync);
static_assertions::assert_impl_all!(TerminalInputWaker: Clone, Send, Sync);

#[derive(Clone, Debug, Eq, PartialEq)]
struct ModeSnapshot {
    input: InputFlags,
    output: OutputFlags,
    local: LocalFlags,
    minimum: u8,
    timeout: u8,
}

struct PtyChild {
    child: Child,
    master: File,
    baseline: ModeSnapshot,
    output: Vec<u8>,
}

impl PtyChild {
    fn spawn(mode: &str, rows: u16, columns: u16) -> io::Result<Self> {
        let size = libc::winsize {
            ws_row: rows,
            ws_col: columns,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = openpty(Some(&size), None).map_err(io::Error::other)?;
        let baseline = snapshot(&pty.master)?;
        let control = File::from(pty.slave.try_clone()?);
        let slave_fd = control.as_raw_fd();
        let stdin = File::from(pty.slave.try_clone()?);
        let stdout = File::from(pty.slave.try_clone()?);
        let stderr = File::from(pty.slave);
        let mut command = fixture_command(mode, slave_fd, mode == "probe")?;

        command
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));

        let child = command.spawn();
        drop(control);
        let child = child?;
        let master = File::from(pty.master);

        fcntl(&master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(io::Error::other)?;

        Ok(Self {
            child,
            master,
            baseline,
            output: Vec::new(),
        })
    }

    fn pid(&self) -> Pid {
        Pid::from_raw(i32::try_from(self.child.id()).expect("child pid should fit i32"))
    }

    fn wait_for(&mut self, needle: &str) -> io::Result<String> {
        let deadline = Instant::now() + DEADLINE;

        loop {
            self.read_available()?;

            let output = String::from_utf8_lossy(&self.output);

            if output.contains(needle) {
                return Ok(output.into_owned());
            }

            if let Some(status) = self.child.try_wait()? {
                return Err(io::Error::other(format!(
                    "child exited before {needle:?}: {status}; output={output:?}"
                )));
            }

            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("deadline waiting for {needle:?}; output={output:?}"),
                ));
            }

            thread::sleep(Duration::from_millis(5));
        }
    }

    fn read_available(&mut self) -> io::Result<()> {
        let mut bytes = [0_u8; 1024];

        loop {
            match self.master.read(&mut bytes) {
                Ok(0) => return Ok(()),
                Ok(read) => self.output.extend_from_slice(&bytes[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.raw_os_error() == Some(libc::EIO) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }

    /// The terminal accepts about a kilobyte before the fixture has to read it.
    fn send(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        let deadline = Instant::now() + DEADLINE;

        while !bytes.is_empty() {
            match self.master.write(bytes) {
                Ok(written) => bytes = &bytes[written..],
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    fn mode(&self) -> io::Result<ModeSnapshot> {
        snapshot(&self.master)
    }

    fn wait_for_exit(&mut self) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + DEADLINE;

        loop {
            let status = self.child.try_wait()?;
            // macOS delays the exit of a program whose output nobody reads.
            self.read_available()?;

            if let Some(status) = status {
                return Ok(status);
            }

            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("child {} did not exit", self.child.id()),
                ));
            }

            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = kill(self.pid(), Signal::SIGKILL);
            let _ = self.child.wait();
        }
    }
}

fn fixture_command(
    mode: &str,
    slave_fd: libc::c_int,
    controlling_terminal: bool,
) -> io::Result<Command> {
    let mut command = Command::new(env::current_exe()?);

    command
        .args([
            "terminal_fixture",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(FIXTURE_MODE, mode)
        .env("TERM", "xterm-256color")
        .env_remove("COLORTERM")
        .env_remove("NO_COLOR");

    // SAFETY: only async-signal-safe session and ioctl operations run between fork and exec.
    if controlling_terminal {
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }

                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }

                Ok(())
            });
        }
    }

    Ok(command)
}

fn snapshot(fd: &impl AsFd) -> io::Result<ModeSnapshot> {
    let termios = tcgetattr(fd).map_err(io::Error::other)?;

    Ok(ModeSnapshot {
        input: termios.input_flags,
        output: termios.output_flags,
        local: termios.local_flags,
        minimum: termios.control_chars[SpecialCharacterIndices::VMIN as usize],
        timeout: termios.control_chars[SpecialCharacterIndices::VTIME as usize],
    })
}

fn assert_raw(mode: &ModeSnapshot) {
    assert!(!mode.local.contains(LocalFlags::ICANON));
    assert!(!mode.local.contains(LocalFlags::ECHO));
}

#[track_caller]
fn assert_restored(actual: &ModeSnapshot, baseline: &ModeSnapshot) {
    assert_eq!(
        without_pending_input(actual),
        without_pending_input(baseline)
    );
}

fn without_pending_input(mode: &ModeSnapshot) -> ModeSnapshot {
    let mut mode = mode.clone();

    mode.local.remove(LocalFlags::PENDIN);

    mode
}

/// The kernel's view of `pid` and of this test process: run state, parent,
/// process group, session, controlling terminal, and signal masks.
fn process_report(pid: Pid) -> String {
    [pid.to_string(), "self".to_owned()]
        .iter()
        .map(|process| {
            let stat = std::fs::read_to_string(format!("/proc/{process}/stat"));
            let status = std::fs::read_to_string(format!("/proc/{process}/status"));

            match (stat, status) {
                (Ok(stat), Ok(status)) => {
                    // state ppid pgrp session tty_nr tpgid, after the parenthesized command.
                    let fields = stat
                        .rsplit_once(')')
                        .map_or("", |(_, fields)| fields)
                        .split_whitespace()
                        .take(6)
                        .collect::<Vec<_>>()
                        .join(" ");
                    let masks = status
                        .lines()
                        .filter(|line| {
                            ["SigPnd", "ShdPnd", "SigBlk", "SigIgn", "SigCgt"]
                                .iter()
                                .any(|key| line.starts_with(key))
                        })
                        .collect::<Vec<_>>()
                        .join(" ");

                    format!("{process}: state/ppid/pgrp/session/tty/tpgid={fields} {masks}")
                }
                (Err(error), _) | (_, Err(error)) => {
                    format!("{process}: /proc unavailable: {error}")
                }
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn set_size(fd: &File, rows: u16, columns: u16) -> io::Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    // SAFETY: TIOCSWINSZ reads the complete value through a valid PTY master descriptor.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &size) };

    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[test]
fn bounded_feed_reports_capacity_deadline_and_closure() {
    let (sender, receiver) = event_feed(NonZeroUsize::MIN);
    let event = TerminalEvent::Resize(TerminalSize::new(24, 80));

    assert_eq!(sender.publish(event.clone()), Ok(()));
    assert_eq!(
        sender.publish(event.clone()),
        Err(PublishError::Full(event.clone()))
    );
    assert_eq!(receiver.receive_timeout(Duration::ZERO), Ok(event));
    assert_eq!(
        receiver.receive_timeout(Duration::ZERO),
        Err(ReceiveError::TimedOut)
    );

    drop(receiver);

    let rejected = TerminalEvent::FocusLost;

    assert_eq!(
        sender.publish(rejected.clone()),
        Err(PublishError::Closed(rejected))
    );
}

#[test]
fn color_measurement_is_explicit() {
    assert_eq!(
        resolve_color(Some(OsStr::new("xterm-256color")), None, false),
        ColorCapability::Ansi256
    );
    assert_eq!(
        resolve_color(Some(OsStr::new("xterm-direct")), None, false),
        ColorCapability::TrueColor
    );
    assert_eq!(
        resolve_color(Some(OsStr::new("Foot-Direct")), None, false),
        ColorCapability::TrueColor
    );
    assert_eq!(
        resolve_color(Some(OsStr::new("PUTTY-256COLOR")), None, false),
        ColorCapability::Ansi256
    );
    assert_eq!(
        resolve_color(Some(OsStr::new("putty-256")), None, false),
        ColorCapability::Ansi256
    );
    assert_eq!(
        resolve_color(
            Some(OsStr::new("xterm")),
            Some(OsStr::new("truecolor")),
            false,
        ),
        ColorCapability::TrueColor
    );
    assert_eq!(
        resolve_color(Some(OsStr::new("xterm")), None, true),
        ColorCapability::None
    );
    assert_eq!(
        resolve_color(Some(OsStr::new("dumb")), None, false),
        ColorCapability::None
    );
    assert_eq!(
        resolve_color(None, Some(OsStr::new("truecolor")), false),
        ColorCapability::TrueColor
    );
    assert_eq!(
        resolve_color(None, Some(OsStr::new("unknown")), false),
        ColorCapability::None
    );
    assert_eq!(resolve_color(None, None, false), ColorCapability::None);
    assert_eq!(
        resolve_color(Some(OsStr::from_bytes(b"xterm-\xff")), None, false),
        ColorCapability::Ansi16
    );
    assert_eq!(
        resolve_color(
            Some(OsStr::new("xterm-256color")),
            Some(OsStr::new("truecolor")),
            true,
        ),
        ColorCapability::None
    );
}

#[test]
fn public_value_constructors_preserve_invariants() {
    let config = TerminalInputConfig::default()
        .mouse_capture()
        .focus_events()
        .bracketed_paste()
        .keyboard_enhancements(KeyboardEnhancementFlags::REPORT_EVENT_TYPES);

    assert_eq!(
        config.modes(),
        TerminalInputModes::MOUSE | TerminalInputModes::FOCUS | TerminalInputModes::BRACKETED_PASTE
    );
    assert_eq!(
        config.keyboard(),
        KeyboardEnhancementFlags::REPORT_EVENT_TYPES
    );

    let event = TerminalKeyEvent::new(
        TerminalKeyCode::Named(TerminalNamedKey::Enter),
        TerminalKeyModifiers::CONTROL,
        TerminalKeyEventKind::Press,
        TerminalKeyEventState::KEYPAD,
    );

    assert_eq!(
        event.code(),
        TerminalKeyCode::Named(TerminalNamedKey::Enter)
    );
    assert_eq!(event.modifiers(), TerminalKeyModifiers::CONTROL);
    assert_eq!(event.kind(), TerminalKeyEventKind::Press);
    assert_eq!(event.state(), TerminalKeyEventState::KEYPAD);

    let process_group = ProcessGroupId::new(7).expect("nonzero process group");
    assert_eq!(ProcessGroupId::new(0), None);
    assert_eq!(ProcessGroupId::new(-1), None);
    let attached = AttachedTerminalFacts::new(
        Some(TerminalSize::new(24, 80)),
        ColorCapability::Ansi256,
        ForegroundStatus::Foreground { process_group },
    );
    let facts = TerminalFacts::Attached(attached);

    assert!(facts.is_terminal());
    assert_eq!(facts.size(), Some(TerminalSize::new(24, 80)));
    assert_eq!(facts.color(), ColorCapability::Ansi256);
}

#[test]
fn pty_probe_reports_tty_width_color_and_foreground_ownership() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("probe", 31, 97)?;
    let output = fixture.wait_for("STDOUT")?;
    let status = fixture.wait_for_exit()?;

    assert!(status.success(), "{status}; {output}");
    assert!(output.contains("STDIN tty=true size=31x97 color=ansi256"));
    assert!(output.contains("owns_foreground=true"));
    assert!(output.contains("STDOUT tty=true size=31x97 color=ansi256"));
    assert!(output.contains("STDIN_STD true"));
    assert!(output.contains("STDOUT_STD true"));

    Ok(())
}

#[test]
fn redirected_streams_have_no_size_or_color() -> io::Result<()> {
    let size = libc::winsize {
        ws_row: 33,
        ws_col: 88,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(Some(&size), None).map_err(io::Error::other)?;
    let control = File::from(pty.slave.try_clone()?);
    let slave_fd = control.as_raw_fd();
    let stdin = File::from(pty.slave);
    let _master = File::from(pty.master);
    let child = fixture_command("probe", slave_fd, true)?
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    drop(control);
    let mut child = child?;
    let deadline = Instant::now() + DEADLINE;

    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }

        if Instant::now() >= deadline {
            kill(
                Pid::from_raw(i32::try_from(child.id()).expect("child pid should fit i32")),
                Signal::SIGKILL,
            )
            .map_err(io::Error::other)?;
            child.wait()?;

            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "redirected probe did not exit",
            ));
        }

        thread::sleep(Duration::from_millis(5));
    };

    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("stdout was configured as piped")
        .read_to_string(&mut stdout)?;

    assert!(status.success(), "{status}");
    assert!(stdout.contains("STDIN tty=true size=33x88 color=ansi256"));
    assert!(stdout.contains("owns_foreground=true"));
    assert!(stdout.contains("STDOUT tty=false size=none color=none"));

    Ok(())
}

#[test]
fn normalized_key_and_resize_are_observed() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("events", 24, 80)?;

    fixture.wait_for("READY")?;
    assert_raw(&fixture.mode()?);

    fixture.send(b"\x1b[A")?;
    fixture.wait_for("KEY up")?;

    set_size(&fixture.master, 42, 123)?;
    kill(fixture.pid(), Signal::SIGWINCH).map_err(io::Error::other)?;
    fixture.wait_for("RESIZE 42x123")?;

    fixture.send(&[0x04])?;
    assert!(fixture.wait_for_exit()?.success());
    assert_restored(&fixture.mode()?, &fixture.baseline);

    Ok(())
}

#[test]
fn a_passed_deadline_still_reports_a_wake_and_waiting_input() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("passed-deadline", 24, 80)?;

    fixture.wait_for("WAITS [Woken, Deadline]")?;
    fixture.send(b"\x1b[A")?;
    fixture.wait_for("KEY up")?;

    fixture.send(&[0x04])?;
    assert!(fixture.wait_for_exit()?.success());

    Ok(())
}

#[test]
fn a_deadline_years_ahead_is_accepted() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("far-deadline", 24, 80)?;

    fixture.wait_for("WAIT Woken")?;
    assert!(fixture.wait_for_exit()?.success());

    Ok(())
}

#[test]
fn a_key_pressed_after_a_wake_is_read_at_once() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("wake-then-key", 24, 80)?;

    fixture.wait_for("READY")?;
    fixture.send(b"\x1b[A")?;
    fixture.wait_for("KEY up")?;
    fixture.wait_for("WOKEN")?;

    assert!(fixture.wait_for_exit()?.success());

    Ok(())
}

#[test]
fn a_wake_while_a_key_waits_loses_neither() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("key-then-wake", 24, 80)?;

    fixture.wait_for("READY")?;
    fixture.send(b"\x1b[A")?;
    fixture.wait_for("KEY up")?;
    fixture.wait_for("WOKEN")?;

    assert!(fixture.wait_for_exit()?.success());

    Ok(())
}

#[test]
fn many_wakes_before_a_wait_count_as_one() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("many-wakes", 24, 80)?;

    fixture.wait_for("WAITS [Woken, Deadline]")?;
    assert!(fixture.wait_for_exit()?.success());

    Ok(())
}

#[test]
fn a_bracketed_paste_arrives_whole() -> io::Result<()> {
    for length in [3_000, 100_000] {
        let mut fixture = PtyChild::spawn("bracketed-paste", 24, 80)?;

        fixture.wait_for("READY")?;
        fixture.send(format!("\x1b[200~{}\x1b[201~", pasted_text(length)).as_bytes())?;
        fixture.wait_for(&format!("PASTED {length} intact"))?;

        fixture.send(&[0x04])?;
        assert!(fixture.wait_for_exit()?.success());
    }

    Ok(())
}

#[test]
fn a_paste_without_brackets_arrives_whole() -> io::Result<()> {
    for length in [3_000, 100_000] {
        let mut fixture = PtyChild::spawn("plain-paste", 24, 80)?;

        fixture.wait_for("READY")?;
        fixture.send(pasted_text(length).as_bytes())?;
        fixture.wait_for(&format!("PASTED {length} intact"))?;

        fixture.send(&[0x04])?;
        assert!(fixture.wait_for_exit()?.success());
    }

    Ok(())
}

#[test]
fn normal_error_and_panic_restore_the_terminal() -> io::Result<()> {
    for mode in ["normal", "error", "panic"] {
        let mut fixture = PtyChild::spawn(mode, 24, 80)?;

        fixture.wait_for("READY")?;
        assert_raw(&fixture.mode()?);
        fixture.send(b"x")?;

        let status = fixture.wait_for_exit()?;

        if mode == "normal" {
            assert!(status.success());
        } else {
            assert!(!status.success());
        }

        assert_restored(&fixture.mode()?, &fixture.baseline);
    }

    Ok(())
}

#[test]
fn externally_active_raw_mode_is_rejected_without_claiming_it() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("external-raw", 24, 80)?;
    let output = fixture.wait_for("EXTERNAL_RAW_REJECTED")?;
    let status = fixture.wait_for_exit()?;

    assert!(status.success(), "{status}; {output}");
    assert_restored(&fixture.mode()?, &fixture.baseline);

    Ok(())
}

#[test]
fn handled_termination_signals_restore_the_terminal() -> io::Result<()> {
    for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        let mut fixture = PtyChild::spawn("signal", 24, 80)?;

        fixture.wait_for("READY")?;
        assert_raw(&fixture.mode()?);
        kill(fixture.pid(), signal).map_err(io::Error::other)?;

        assert!(!fixture.wait_for_exit()?.success());
        assert_restored(&fixture.mode()?, &fixture.baseline);
    }

    Ok(())
}

#[test]
fn suspend_restores_and_continue_reenters_raw_mode() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("suspend", 24, 80)?;

    fixture.wait_for("READY")?;
    assert_raw(&fixture.mode()?);
    kill(fixture.pid(), Signal::SIGTSTP).map_err(io::Error::other)?;
    fixture.wait_for("SUSPENDING")?;

    let deadline = Instant::now() + DEADLINE;

    loop {
        match waitpid(
            fixture.pid(),
            Some(WaitPidFlag::WUNTRACED | WaitPidFlag::WNOHANG),
        )
        .map_err(io::Error::other)?
        {
            WaitStatus::Stopped(pid, Signal::SIGSTOP) if pid == fixture.pid() => break,
            WaitStatus::StillAlive if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            status => {
                return Err(io::Error::other(format!(
                    "unexpected stop state: {status:?}"
                )));
            }
        }
    }

    let stopped = fixture.mode()?;
    let report = process_report(fixture.pid());

    fixture.read_available()?;
    assert_eq!(
        without_pending_input(&stopped),
        without_pending_input(&fixture.baseline),
        "the stopped fixture left the terminal raw; {report}; output={:?}",
        String::from_utf8_lossy(&fixture.output)
    );

    kill(fixture.pid(), Signal::SIGCONT).map_err(io::Error::other)?;
    fixture.wait_for("RESUMED")?;
    assert_raw(&fixture.mode()?);

    fixture.send(&[0x04])?;
    assert!(fixture.wait_for_exit()?.success());
    assert_restored(&fixture.mode()?, &fixture.baseline);

    Ok(())
}

#[test]
#[ignore = "subprocess fixture"]
fn terminal_fixture() -> io::Result<()> {
    let Some(mode) = env::var_os(FIXTURE_MODE) else {
        return Ok(());
    };

    run_fixture(&mode.to_string_lossy())
}

fn run_fixture(mode: &str) -> io::Result<()> {
    match mode {
        "probe" => probe(),
        "events" => events(),
        "passed-deadline" => passed_deadline(),
        "far-deadline" => far_deadline(),
        "wake-then-key" => wake_then_key(),
        "key-then-wake" => key_then_wake(),
        "many-wakes" => many_wakes(),
        "bracketed-paste" => paste(TerminalInputConfig::default().bracketed_paste()),
        "plain-paste" => paste(TerminalInputConfig::default()),
        "normal" => exit_path(ExitPath::Normal),
        "error" => exit_path(ExitPath::Error),
        "panic" => exit_path(ExitPath::Panic),
        "external-raw" => external_raw(),
        "signal" => signal_exit(),
        "suspend" => suspend(),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unknown terminal fixture mode",
        )),
    }
}

fn external_raw() -> io::Result<()> {
    crossterm::terminal::enable_raw_mode()?;

    let result = TerminalInput::open(TerminalInputConfig::default(), io::stdout());

    crossterm::terminal::disable_raw_mode()?;

    assert!(matches!(result, Err(TerminalInputError::ExternalRawMode)));

    println!("EXTERNAL_RAW_REJECTED");
    io::stdout().flush()
}

fn probe() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let term = env::var_os("TERM");
    let colorterm = env::var_os("COLORTERM");
    let no_color = env::var_os("NO_COLOR").is_some();
    let stdin_facts = inspect_terminal(
        stdin.as_fd(),
        term.as_deref(),
        colorterm.as_deref(),
        no_color,
    );
    let stdout_facts = inspect_terminal(
        stdout.as_fd(),
        term.as_deref(),
        colorterm.as_deref(),
        no_color,
    );

    println!("STDIN {}", facts(&stdin_facts));
    println!("STDOUT {}", facts(&stdout_facts));
    println!("STDIN_STD {}", stdin.is_terminal());
    println!("STDOUT_STD {}", stdout.is_terminal());

    Ok(())
}

fn facts(facts: &TerminalFacts) -> String {
    let size = facts.size().map_or_else(|| "none".to_owned(), size_string);
    let (foreground, owns_foreground) = match facts.foreground() {
        Some(ForegroundStatus::Foreground { process_group }) => {
            (process_group.get().to_string(), true)
        }
        Some(ForegroundStatus::Background {
            foreground_process_group,
            ..
        }) => (foreground_process_group.get().to_string(), false),
        Some(ForegroundStatus::Unsupported | ForegroundStatus::Unavailable) | None => {
            ("none".to_owned(), false)
        }
        Some(_) => ("unknown".to_owned(), false),
    };
    let color = match facts.color() {
        ColorCapability::None => "none",
        ColorCapability::Ansi16 => "ansi16",
        ColorCapability::Ansi256 => "ansi256",
        ColorCapability::TrueColor => "truecolor",
        _ => "unknown",
    };

    format!(
        "tty={} size={size} color={color} foreground={foreground} owns_foreground={}",
        facts.is_terminal(),
        owns_foreground
    )
}

fn size_string(size: TerminalSize) -> String {
    format!("{}x{}", size.rows(), size.columns())
}

fn events() -> io::Result<()> {
    let mut input = configured_input()?;
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;

    ready()?;

    loop {
        if signals.pending().next().is_some() {
            input.suspend().map_err(io::Error::other)?;

            return Ok(());
        }

        match input
            .wait(Some(Instant::now() + Duration::from_millis(10)))
            .map_err(io::Error::other)?
        {
            TerminalInputWait::Event(TerminalEvent::Key(event)) if is_end_of_input(event) => {
                return Ok(());
            }
            TerminalInputWait::Event(TerminalEvent::Key(event)) => {
                println!("KEY {}", key_name(event));
                io::stdout().flush()?;
            }
            TerminalInputWait::Event(TerminalEvent::Resize(size)) => {
                println!("RESIZE {}", size_string(size));
                io::stdout().flush()?;
            }
            TerminalInputWait::Event(_)
            | TerminalInputWait::Woken
            | TerminalInputWait::Deadline => {}
            _ => {}
        }
    }
}

/// Every wait here starts after its deadline.
fn passed_deadline() -> io::Result<()> {
    let mut input = configured_input()?;
    let waker = input.waker();
    let mut wait = || input.wait(Some(Instant::now())).map_err(io::Error::other);

    waker.wake().map_err(io::Error::other)?;
    println!("WAITS {:?}", [wait()?, wait()?]);
    io::stdout().flush()?;

    loop {
        match wait()? {
            TerminalInputWait::Event(TerminalEvent::Key(event)) if is_end_of_input(event) => {
                return Ok(());
            }
            TerminalInputWait::Event(TerminalEvent::Key(event)) => {
                println!("KEY {}", key_name(event));
                io::stdout().flush()?;
            }
            _ => thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn far_deadline() -> io::Result<()> {
    let mut input = configured_input()?;
    let years_ahead = Instant::now() + Duration::from_secs(4_000 * 24 * 60 * 60);

    input.waker().wake().map_err(io::Error::other)?;
    println!(
        "WAIT {:?}",
        input.wait(Some(years_ahead)).map_err(io::Error::other)?
    );

    io::stdout().flush()
}

fn wake_then_key() -> io::Result<()> {
    let mut input = configured_input()?;

    input.waker().wake().map_err(io::Error::other)?;
    ready()?;
    wait_until_readable()?;

    report_two_waits(&mut input)
}

fn key_then_wake() -> io::Result<()> {
    let mut input = configured_input()?;

    ready()?;
    wait_until_readable()?;
    input.waker().wake().map_err(io::Error::other)?;

    report_two_waits(&mut input)
}

fn many_wakes() -> io::Result<()> {
    let mut input = configured_input()?;
    let waker = input.waker();

    for _ in 0..10_000 {
        waker.wake().map_err(io::Error::other)?;
    }

    let mut wait = || input.wait(Some(Instant::now())).map_err(io::Error::other);

    println!("WAITS {:?}", [wait()?, wait()?]);
    io::stdout().flush()
}

/// Returns once the terminal holds input, without reading it.
fn wait_until_readable() -> io::Result<()> {
    let stdin = io::stdin();

    poll(&mut [PollFd::new(&stdin, PollFlags::IN)], None)?;

    Ok(())
}

/// Neither wait has a deadline, so a key or a wake that is left behind hangs.
fn report_two_waits(input: &mut TerminalInput) -> io::Result<()> {
    for _ in 0..2 {
        match input.wait(None).map_err(io::Error::other)? {
            TerminalInputWait::Event(TerminalEvent::Key(event)) => {
                println!("KEY {}", key_name(event));
            }
            TerminalInputWait::Woken => println!("WOKEN"),
            other => println!("{other:?}"),
        }

        io::stdout().flush()?;
    }

    Ok(())
}

/// Reports the text received so far each time the input pauses.
fn paste(config: TerminalInputConfig) -> io::Result<()> {
    let mut input = TerminalInput::open(config, io::stdout()).map_err(io::Error::other)?;
    let mut text = String::new();
    let mut reported = 0;

    ready()?;

    loop {
        match input
            .wait(Some(Instant::now() + Duration::from_millis(50)))
            .map_err(io::Error::other)?
        {
            TerminalInputWait::Event(TerminalEvent::Paste(pasted)) => text.push_str(&pasted),
            TerminalInputWait::Event(TerminalEvent::Key(event)) if is_end_of_input(event) => {
                return Ok(());
            }
            TerminalInputWait::Event(TerminalEvent::Key(event)) => {
                if let TerminalKeyCode::Character(character) = event.code() {
                    text.push(character);
                }
            }
            TerminalInputWait::Deadline if text.len() != reported => {
                reported = text.len();

                let state = if text == pasted_text(reported) {
                    "intact"
                } else {
                    "changed"
                };

                println!("PASTED {reported} {state}");
                io::stdout().flush()?;
            }
            _ => {}
        }
    }
}

fn pasted_text(length: usize) -> String {
    ('a'..='z').cycle().take(length).collect()
}

fn configured_input() -> io::Result<TerminalInput> {
    let config = TerminalInputConfig::default()
        .mouse_capture()
        .focus_events()
        .bracketed_paste()
        .keyboard_enhancements(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES,
        );
    let stdout = io::stdout();
    let control = File::from(stdout.as_fd().try_clone_to_owned()?);

    TerminalInput::open(config, control).map_err(io::Error::other)
}

fn is_end_of_input(event: TerminalKeyEvent) -> bool {
    event.code() == TerminalKeyCode::Character('d')
        && event.modifiers().contains(TerminalKeyModifiers::CONTROL)
}

fn key_name(event: TerminalKeyEvent) -> &'static str {
    match event.code() {
        TerminalKeyCode::Named(TerminalNamedKey::Up) => "up",
        _ => "other",
    }
}

enum ExitPath {
    Normal,
    Error,
    Panic,
}

fn exit_path(path: ExitPath) -> io::Result<()> {
    let _input = configured_input()?;
    let duplicate = RawMode::enable()
        .err()
        .expect("one process cannot own two raw-mode guards");

    assert!(matches!(duplicate, TerminalControlError::AlreadyOwned));

    let duplicate_input = TerminalInput::open(TerminalInputConfig::default(), io::stdout())
        .err()
        .expect("raw-mode ownership should exclude terminal input");

    assert!(matches!(duplicate_input, TerminalInputError::AlreadyOwned));

    ready()?;
    wait_for_release()?;

    match path {
        ExitPath::Normal => Ok(()),
        ExitPath::Error => Err(io::Error::other("requested fixture error")),
        ExitPath::Panic => panic!("requested fixture panic"),
    }
}

fn wait_for_release() -> io::Result<()> {
    let mut byte = [0_u8; 1];

    loop {
        if io::stdin().read(&mut byte)? == 1 {
            return Ok(());
        }
    }
}

fn signal_exit() -> io::Result<()> {
    let mut input = configured_input()?;
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;

    ready()?;

    loop {
        if let Some(signal) = signals.pending().next() {
            input.suspend().map_err(io::Error::other)?;
            println!("SIGNAL {signal}");
            io::stdout().flush()?;

            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("handled termination signal {signal}"),
            ));
        }

        thread::sleep(Duration::from_millis(5));
    }
}

fn suspend() -> io::Result<()> {
    let mut input = TerminalInput::open(TerminalInputConfig::default(), io::stdout())
        .map_err(io::Error::other)?;
    let mut signals = Signals::new([SIGTSTP])?;

    ready()?;

    loop {
        for signal in signals.pending() {
            match signal {
                SIGTSTP => {
                    input.suspend().map_err(io::Error::other)?;
                    assert_eq!(input.state(), TerminalInputState::Suspended);
                    println!("SUSPENDING");
                    io::stdout().flush()?;
                    // Directed at this thread: a process-directed stop can be
                    // taken by another thread and let this one run on.
                    raise(Signal::SIGSTOP).map_err(io::Error::other)?;
                    input.resume().map_err(io::Error::other)?;
                    assert_eq!(input.state(), TerminalInputState::Active);
                    println!("RESUMED");
                    io::stdout().flush()?;
                }
                _ => unreachable!(),
            }
        }

        if matches!(
            input
                .wait(Some(Instant::now() + Duration::from_millis(10)))
                .map_err(io::Error::other)?,
            TerminalInputWait::Event(TerminalEvent::Key(event)) if is_end_of_input(event)
        ) {
            return Ok(());
        }
    }
}

fn ready() -> io::Result<()> {
    println!("READY");
    io::stdout().flush()
}
