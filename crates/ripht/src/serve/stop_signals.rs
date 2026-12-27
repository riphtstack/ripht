//! OS signal listeners for stopping or rolling a running HTTP server.

use std::io;
use std::time::Duration;

use ripht_host::ShutdownRequest;

/// An OS signal asking a running HTTP server to stop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopSignal {
    /// `SIGINT` on Unix, or `Ctrl-C` / `Ctrl-Break` on Windows: drain in-flight requests, then stop.
    Interrupt,
    /// `SIGTERM` on Unix: drain in-flight requests, then stop.
    #[cfg(unix)]
    Terminate,
    /// Console window close on Windows: drain in-flight requests and stop inside the 5 seconds
    /// Windows allows.
    #[cfg(windows)]
    Close,
}

impl StopSignal {
    /// Returns the request that drains and stops a server for this signal.
    #[must_use]
    pub fn shutdown_request(self) -> ShutdownRequest {
        let (reason, drain, deadline) = match self {
            Self::Interrupt => ("server signal", 5, 10),
            #[cfg(unix)]
            Self::Terminate => ("server signal", 5, 10),
            #[cfg(windows)]
            Self::Close => ("console closed", 3, 4),
        };

        ShutdownRequest::graceful()
            .reason(reason)
            .drain(Duration::from_secs(drain))
            .deadline(Duration::from_secs(deadline))
            .build()
            .expect("every drain ends before its deadline")
    }
}

/// Async listener for server shutdown signals (`SIGINT` and `SIGTERM` on Unix;
/// `Ctrl-C`, `Ctrl-Break`, and console close on Windows).
///
/// On Windows, constructing this clears any inherited ignore-`Ctrl-C` process
/// flag so interactive interrupts still reach the server.
pub struct StopSignals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    worker_heard_close: ripht_host::ConsoleClosing,
    /// A console closes once, and this process's own notice can follow a
    /// worker's.
    #[cfg(windows)]
    closing: bool,
}

impl StopSignals {
    /// Starts listening for shutdown signals inside an active Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns the OS error if registering a signal handler fails.
    #[cfg(unix)]
    pub fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    /// Starts listening for Windows console control events inside an active Tokio runtime.
    ///
    /// Tokio's handler holds console close until the process exits, giving the
    /// drain that [`StopSignal::Close`] starts Windows' 5-second shutdown window
    /// to finish. Create it before the workers start, so that they can report a
    /// closing console.
    ///
    /// # Errors
    ///
    /// Returns the OS error if clearing the `Ctrl-C` flag or registering a console handler fails.
    #[cfg(windows)]
    pub fn new() -> io::Result<Self> {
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
            closing: false,
        })
    }

    /// Waits for the next shutdown signal.
    pub async fn recv(&mut self) -> StopSignal {
        #[cfg(unix)]
        {
            tokio::select! {
                biased;
                _ = self.interrupt.recv() => StopSignal::Interrupt,
                _ = self.terminate.recv() => StopSignal::Terminate,
            }
        }
        #[cfg(windows)]
        {
            let signal = tokio::select! {
                biased;
                _ = self.ctrl_close.recv(), if !self.closing => StopSignal::Close,
                () = self.worker_heard_close.heard(), if !self.closing => StopSignal::Close,
                _ = self.ctrl_c.recv() => StopSignal::Interrupt,
                _ = self.ctrl_break.recv() => StopSignal::Interrupt,
            };
            if signal == StopSignal::Close {
                self.closing = true;
                hold_console_close();
            }
            signal
        }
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

/// Async listener for `SIGHUP`, which triggers a zero-downtime worker reload on Unix.
///
/// Windows has no `SIGHUP` equivalent, so [`recv`](Self::recv) remains pending
/// indefinitely there.
pub struct RollSignal {
    #[cfg(unix)]
    hangup: tokio::signal::unix::Signal,
}

impl RollSignal {
    /// Starts listening for `SIGHUP` inside an active Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns the OS error if registering the `SIGHUP` handler fails.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            hangup: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?,
        })
    }

    /// Waits for the next `SIGHUP` signal.
    pub async fn recv(&mut self) {
        #[cfg(unix)]
        self.hangup.recv().await;
        #[cfg(windows)]
        std::future::pending::<()>().await;
    }
}
