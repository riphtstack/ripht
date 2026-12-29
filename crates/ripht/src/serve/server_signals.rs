//! The OS signals that stop a running HTTP server or replace its workers.

#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use ripht_host::ShutdownRequest;
#[cfg(unix)]
use tokio::time::Instant;

/// How long a terminal may take to close after its `SIGHUP`: a shell passes the
/// signal on before it ends.
#[cfg(unix)]
const HANGUP_SETTLES: Duration = Duration::from_millis(100);

/// An OS signal asking a running HTTP server to stop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopSignal {
    /// `SIGINT` on Unix, or `Ctrl-C` / `Ctrl-Break` on Windows: drain in-flight requests, then stop.
    Interrupt,
    /// `SIGTERM` on Unix: drain in-flight requests, then stop.
    #[cfg(unix)]
    Terminate,
    /// The terminal the server started on, or its console window on Windows, closed: drain
    /// in-flight requests, then stop. Windows allows 5 seconds for both.
    TerminalClosed,
}

impl StopSignal {
    /// Returns the request that drains and stops a server for this signal.
    #[must_use]
    pub fn shutdown_request(self) -> ShutdownRequest {
        let (reason, drain, deadline) = match self {
            Self::Interrupt => ("server signal", 5, 10),
            #[cfg(unix)]
            Self::Terminate => ("server signal", 5, 10),
            #[cfg(unix)]
            Self::TerminalClosed => ("terminal closed", 5, 10),
            #[cfg(windows)]
            Self::TerminalClosed => ("terminal closed", 3, 4),
        };

        ShutdownRequest::graceful()
            .reason(reason)
            .drain(Duration::from_secs(drain))
            .deadline(Duration::from_secs(deadline))
            .build()
            .expect("every drain ends before its deadline")
    }
}

/// What a signal asks of a running HTTP server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServerSignal {
    /// Stop with [`StopSignal::shutdown_request`].
    Stop(StopSignal),
    /// Replace every worker: `SIGHUP`, except from a closing terminal. Never sent on Windows.
    Reload,
}

/// Listens for every signal a running HTTP server answers.
///
/// `SIGHUP` asks for a reload, and is also what closing the server's terminal
/// sends. A closed terminal stops the server once, however many `SIGHUP`s it
/// causes, and never ends a drain early. A server that started without a
/// terminal, or with `SIGHUP` ignored as `nohup` leaves it, always reloads.
pub struct ServerSignals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hangup: tokio::signal::unix::Signal,
    /// Whether a `SIGHUP` may come from a closing terminal.
    #[cfg(unix)]
    hangup_may_stop: bool,
    /// When to decide what an unanswered `SIGHUP` means.
    #[cfg(unix)]
    hangup_settles: Option<Instant>,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    worker_heard_close: ripht_host::ConsoleClosing,
    /// A terminal closes once, and both the system and a shell or a worker can
    /// report it.
    terminal_closed: bool,
}

impl ServerSignals {
    /// Starts listening, inside a Tokio runtime with its I/O and time drivers
    /// enabled.
    ///
    /// # Errors
    ///
    /// Returns the OS error if registering a signal handler fails.
    #[cfg(unix)]
    pub fn listen() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        // Asked first: tokio's handler takes the place of an ignored signal.
        let hangup_may_stop = !hangup_is_ignored()? && !terminal_is_closed();

        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            hangup_may_stop,
            hangup_settles: None,
            terminal_closed: false,
        })
    }

    /// Starts listening for Windows console control events, inside a Tokio
    /// runtime.
    ///
    /// Tokio's handler holds console close until the process exits, giving the
    /// drain that [`StopSignal::TerminalClosed`] starts Windows' 5-second
    /// shutdown window to finish. Call it before the workers start, so that they
    /// can report a closing console. It clears an inherited ignore-`Ctrl-C` flag
    /// so interactive interrupts still reach the server.
    ///
    /// # Errors
    ///
    /// Returns the OS error if clearing the `Ctrl-C` flag or registering a console handler fails.
    #[cfg(windows)]
    pub fn listen() -> io::Result<Self> {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

        // SAFETY: a null handler with `FALSE` only clears this process's
        // ignore-Ctrl-C attribute.
        if unsafe { SetConsoleCtrlHandler(None, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
            ctrl_break: tokio::signal::windows::ctrl_break()?,
            ctrl_close: tokio::signal::windows::ctrl_close()?,
            worker_heard_close: ripht_host::ConsoleClosing::listen()?,
            terminal_closed: false,
        })
    }

    /// Waits for the next signal. Dropping the future loses none.
    #[cfg(unix)]
    pub async fn next(&mut self) -> ServerSignal {
        loop {
            tokio::select! {
                biased;
                _ = self.interrupt.recv() => return ServerSignal::Stop(StopSignal::Interrupt),
                _ = self.terminate.recv() => return ServerSignal::Stop(StopSignal::Terminate),
                _ = self.hangup.recv(), if self.hangup_settles.is_none() && !self.terminal_closed => {
                    self.hangup_settles = Some(Instant::now() + HANGUP_SETTLES);
                }
                () = sleep_until(self.hangup_settles), if self.hangup_settles.is_some() => {
                    self.hangup_settles = None;
                    if !self.hangup_may_stop || !terminal_is_closed() {
                        return ServerSignal::Reload;
                    }
                    self.terminal_closed = true;
                    return ServerSignal::Stop(StopSignal::TerminalClosed);
                }
            }
        }
    }

    /// Waits for the next signal.
    #[cfg(windows)]
    pub async fn next(&mut self) -> ServerSignal {
        let signal = tokio::select! {
            biased;
            _ = self.ctrl_close.recv(), if !self.terminal_closed => StopSignal::TerminalClosed,
            () = self.worker_heard_close.heard(), if !self.terminal_closed => StopSignal::TerminalClosed,
            _ = self.ctrl_c.recv() => StopSignal::Interrupt,
            _ = self.ctrl_break.recv() => StopSignal::Interrupt,
        };
        if signal == StopSignal::TerminalClosed {
            self.terminal_closed = true;
            hold_console_close();
        }
        ServerSignal::Stop(signal)
    }

    /// Waits, while a server drains because of `first`, for the signal that
    /// stops it at once: its second interrupt or `SIGTERM`. A closing terminal
    /// is not one, before or during the drain.
    pub async fn second_stop(&mut self, first: StopSignal) {
        let mut requested = first != StopSignal::TerminalClosed;
        loop {
            match self.next().await {
                ServerSignal::Reload | ServerSignal::Stop(StopSignal::TerminalClosed) => {}
                ServerSignal::Stop(_) if requested => return,
                ServerSignal::Stop(_) => requested = true,
            }
        }
    }
}

#[cfg(unix)]
async fn sleep_until(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    }
}

#[cfg(unix)]
fn hangup_is_ignored() -> io::Result<bool> {
    // SAFETY: zeroes are a valid action, and without a new one `sigaction` only
    // writes the current one there.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGHUP, std::ptr::null(), &raw mut current) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(current.sa_sigaction == libc::SIG_IGN)
    }
}

/// Whether this process has no terminal, or one that has closed.
///
/// On macOS `/dev/tty` still opens after its terminal closed, until the
/// session's leader ends, and refuses only a write.
#[cfg(unix)]
fn terminal_is_closed() -> bool {
    let answer = File::options()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open("/dev/tty")
        .and_then(|mut terminal| without_background_stop(|| terminal.write(&[])));

    answer.is_err_and(|error| matches!(error.raw_os_error(), Some(libc::ENXIO | libc::EIO)))
}

/// Runs `write` with `SIGTTOU` blocked, which stops a background process that
/// writes to a terminal in `tostop` mode.
#[cfg(unix)]
fn without_background_stop<T>(write: impl FnOnce() -> T) -> T {
    // SAFETY: both sets are plain data the calls below fill in, and only this
    // thread's mask changes, until `write` returns.
    unsafe {
        let mut blocked: libc::sigset_t = std::mem::zeroed();
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut blocked);
        libc::sigaddset(&raw mut blocked, libc::SIGTTOU);
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const blocked, &raw mut mask);
        let written = write();
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const mask, std::ptr::null_mut());
        written
    }
}

/// Keeps the program running after its server has stopped, for the rest of the
/// 5 seconds Windows allows. Tokio holds a console close only while something
/// listens for it, and the close can reach this process after its workers.
#[cfg(windows)]
fn hold_console_close() {
    if let Ok(listener) = tokio::signal::windows::ctrl_close() {
        std::mem::forget(listener);
    }
}
