#![cfg(unix)]

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::libc;
use nix::pty::openpty;
use nix::sys::signal::{Signal, kill};
use nix::sys::termios::{InputFlags, LocalFlags, OutputFlags, SpecialCharacterIndices, tcgetattr};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

const DEADLINE: Duration = Duration::from_secs(5);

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
        let slave_fd = pty.slave.as_raw_fd();
        let stdin = File::from(pty.slave.try_clone()?);
        let stdout = File::from(pty.slave.try_clone()?);
        let stderr = File::from(pty.slave);
        let mut command = fixture_command(mode, slave_fd);

        command
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));

        let child = command.spawn()?;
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

    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.master.write_all(bytes)
    }

    fn mode(&self) -> io::Result<ModeSnapshot> {
        snapshot(&self.master)
    }

    fn wait_for_exit(&mut self) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + DEADLINE;

        loop {
            if let Some(status) = self.child.try_wait()? {
                self.read_available()?;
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

fn fixture_command(mode: &str, slave_fd: libc::c_int) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_terminal_fixture"));

    command
        .arg(mode)
        .env("TERM", "xterm-256color")
        .env_remove("COLORTERM")
        .env_remove("NO_COLOR");

    // SAFETY: This closure calls only async-signal-safe session and ioctl operations before
    // exec. The captured descriptor is the PTY slave inherited by this exact child.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }

            if libc::ioctl(slave_fd, libc::TIOCSCTTY.into(), 0) == -1 {
                return Err(io::Error::last_os_error());
            }

            Ok(())
        });
    }

    command
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = kill(self.pid(), Signal::SIGKILL);
            let _ = self.child.wait();
        }
    }
}

fn snapshot(fd: &impl std::os::fd::AsFd) -> io::Result<ModeSnapshot> {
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
    assert_eq!(mode.minimum, 0);
    assert_eq!(mode.timeout, 1);
}

fn assert_restored(actual: &ModeSnapshot, baseline: &ModeSnapshot) {
    let mut actual = actual.clone();
    let mut baseline = baseline.clone();

    actual.local.remove(LocalFlags::PENDIN);
    baseline.local.remove(LocalFlags::PENDIN);

    assert_eq!(actual, baseline);
}

fn set_size(fd: &File, rows: u16, columns: u16) -> io::Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    // SAFETY: TIOCSWINSZ reads the complete winsize value for the valid PTY master descriptor.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &size) };

    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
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
    let slave_fd = pty.slave.as_raw_fd();
    let stdin = File::from(pty.slave);
    let _master = File::from(pty.master);
    let mut child = fixture_command("probe", slave_fd)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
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
fn raw_key_bytes_and_resize_are_observed() -> io::Result<()> {
    let mut fixture = PtyChild::spawn("events", 24, 80)?;

    fixture.wait_for("READY")?;
    assert_raw(&fixture.mode()?);

    fixture.send(b"\x1b[A")?;
    fixture.wait_for("KEY 1b5b41")?;

    set_size(&fixture.master, 42, 123)?;
    kill(fixture.pid(), Signal::SIGWINCH).map_err(io::Error::other)?;
    fixture.wait_for("RESIZE 42x123")?;

    fixture.send(&[0x04])?;
    assert!(fixture.wait_for_exit()?.success());
    assert_restored(&fixture.mode()?, &fixture.baseline);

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

    assert_restored(&fixture.mode()?, &fixture.baseline);

    kill(fixture.pid(), Signal::SIGCONT).map_err(io::Error::other)?;
    fixture.wait_for("RESUMED")?;
    assert_raw(&fixture.mode()?);

    fixture.send(&[0x04])?;
    assert!(fixture.wait_for_exit()?.success());
    assert_restored(&fixture.mode()?, &fixture.baseline);

    Ok(())
}
