//! OS signal listeners for stopping or rolling a running HTTP server.

use std::io;

/// An OS signal asking a running HTTP server to stop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopSignal {
    /// `SIGINT` on Unix, or `Ctrl-C` / `Ctrl-Break` on Windows: drain in-flight requests, then stop.
    Interrupt,
    /// `SIGTERM` on Unix: drain in-flight requests, then stop.
    #[cfg(unix)]
    Terminate,
    /// Console window close on Windows: stop immediately within Windows' 5-second exit window.
    #[cfg(windows)]
    Close,
}

impl StopSignal {
    /// Returns `true` when this signal starts a graceful drain before stopping workers.
    #[must_use]
    pub fn drains(self) -> bool {
        match self {
            Self::Interrupt => true,
            #[cfg(unix)]
            Self::Terminate => true,
            #[cfg(windows)]
            Self::Close => false,
        }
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
    /// forced stop triggered by [`StopSignal::Close`] Windows' 5-second shutdown
    /// window to finish.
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
            tokio::select! {
                biased;
                _ = self.ctrl_close.recv() => StopSignal::Close,
                _ = self.ctrl_c.recv() => StopSignal::Interrupt,
                _ = self.ctrl_break.recv() => StopSignal::Interrupt,
            }
        }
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
