//! The signals a server process stops or rolls on.

use std::io;

/// How a signal asks a running server to stop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopSignal {
    /// SIGINT, Ctrl-C or Ctrl-Break: drain, then stop.
    Interrupt,
    /// SIGTERM: drain, then stop.
    #[cfg(unix)]
    Terminate,
    /// The console is closing: stop at once, since Windows ends the process
    /// 5 s after it says so.
    #[cfg(windows)]
    Close,
}

impl StopSignal {
    /// Whether the server drains its requests before it stops.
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

/// The signals a server process stops on: SIGINT and SIGTERM on Unix;
/// Ctrl-C, Ctrl-Break and console close on Windows.
///
/// On Windows, creating it also clears an ignore-Ctrl-C attribute this process
/// inherited from a parent that started it in a new process group.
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
    /// Starts listening. Call inside a Tokio runtime.
    ///
    /// # Errors
    ///
    /// The error the operating system reported registering a handler.
    #[cfg(unix)]
    pub fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    /// Starts listening. Call inside a Tokio runtime.
    ///
    /// Tokio's handler holds a console close until this process exits, so the
    /// stop that follows [`StopSignal::Close`] has Windows' 5 s to finish.
    ///
    /// # Errors
    ///
    /// The error the operating system reported registering a handler.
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

    /// Waits for the next signal.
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

/// SIGHUP, which asks a server to replace its workers. Windows has no
/// counterpart, so there it never arrives.
pub struct RollSignal {
    #[cfg(unix)]
    hangup: tokio::signal::unix::Signal,
}

impl RollSignal {
    /// Starts listening. Call inside a Tokio runtime.
    ///
    /// # Errors
    ///
    /// The error the operating system reported registering the handler.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            hangup: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?,
        })
    }

    /// Waits for the next SIGHUP.
    pub async fn recv(&mut self) {
        #[cfg(unix)]
        self.hangup.recv().await;
        #[cfg(windows)]
        std::future::pending::<()>().await;
    }
}
