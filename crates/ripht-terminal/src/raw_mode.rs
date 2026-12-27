//! Single-owner raw-mode guard with automatic restoration on drop.
//!
//! Normally a terminal buffers input line by line, echoes every keystroke, and
//! translates `Ctrl+C` into a signal. Raw mode turns that off so interactive
//! programs can read individual keypresses right away.
//!
//! Because a process shares one controlling terminal, [`RawMode`] holds a
//! process-wide single-owner lease. Only one guard may own raw mode at a time,
//! and dropping the guard always restores the terminal's original settings —
//! even on early error returns or panic unwinding.

use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU8, Ordering};

#[cfg(windows)]
use crate::sys;

const LEASE_IDLE: u8 = 0;
const LEASE_OWNED: u8 = 1;
const LEASE_POISONED: u8 = 2;

/// Ownership of raw mode. It mirrors the process's one controlling terminal.
static TERMINAL_LEASE: AtomicU8 = AtomicU8::new(LEASE_IDLE);

struct TerminalLease {
    release_state: u8,
}

impl TerminalLease {
    fn ensure_available() -> Result<(), TerminalControlError> {
        match TERMINAL_LEASE.load(Ordering::Acquire) {
            LEASE_IDLE => Ok(()),
            LEASE_OWNED => Err(TerminalControlError::AlreadyOwned),
            LEASE_POISONED => Err(TerminalControlError::Poisoned),
            _ => unreachable!("terminal lease contains an invalid state"),
        }
    }

    fn acquire() -> Result<Self, TerminalControlError> {
        match TERMINAL_LEASE.compare_exchange(
            LEASE_IDLE,
            LEASE_OWNED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(Self {
                release_state: LEASE_IDLE,
            }),
            Err(LEASE_OWNED) => Err(TerminalControlError::AlreadyOwned),
            Err(LEASE_POISONED) => Err(TerminalControlError::Poisoned),
            Err(_) => unreachable!("terminal lease contains an invalid state"),
        }
    }

    fn poison(&mut self) {
        self.release_state = LEASE_POISONED;
    }
}

impl Drop for TerminalLease {
    fn drop(&mut self) {
        TERMINAL_LEASE.store(self.release_state, Ordering::Release);
    }
}

/// Error returned when acquiring, restoring, or re-entering [`RawMode`] or
/// [`AltScreen`](crate::AltScreen).
#[derive(Debug)]
#[non_exhaustive]
pub enum TerminalControlError {
    /// Another guard in this process already owns this terminal state.
    AlreadyOwned,
    /// An earlier guard failed to restore the terminal during `Drop`, leaving
    /// its state uncertain.
    Poisoned,
    /// Raw mode was already enabled outside `ripht-terminal` before this guard
    /// tried to take ownership.
    ExternalRawMode,
    /// The underlying operating-system or terminal backend call failed.
    Backend(io::Error),
}

impl fmt::Display for TerminalControlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyOwned => formatter.write_str("terminal state is already owned"),
            Self::Poisoned => {
                formatter.write_str("terminal state is poisoned after failed restoration")
            }
            Self::ExternalRawMode => {
                formatter.write_str("raw mode is already active outside Ripht")
            }
            Self::Backend(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for TerminalControlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for TerminalControlError {
    fn from(error: io::Error) -> Self {
        Self::Backend(error)
    }
}

/// Guard that enables terminal raw mode and restores it automatically on drop.
///
/// While a `RawMode` guard is active, keypresses arrive immediately without
/// waiting for Enter and without echoing to the screen. Dropping the guard
/// restores the previous terminal mode during normal return, `?` error return,
/// and panic unwinding.
///
/// Use [`Self::restore`] before suspending the process (for example on
/// `SIGTSTP`) or spawning an interactive child process, then call
/// [`Self::reenter`] once control returns. If an explicit [`Self::restore`]
/// fails, the guard stays active so you can retry it. If restoration fails
/// during [`Drop`], the process-wide lease becomes poisoned so later guards
/// refuse to overwrite an uncertain terminal state.
///
/// # Signals and abrupt exits
///
/// `RawMode` does not install OS signal handlers. Route catchable signals to a
/// normal thread and call [`Self::restore`] (or drop the guard) there — never
/// from inside an OS signal handler, because restoration locks and performs
/// I/O. Paths that skip destructors (`SIGKILL`, [`std::process::abort`],
/// [`std::process::exit`]) cannot restore the terminal.
///
/// # Platform details
///
/// On Unix, raw-mode transitions go through `crossterm`. On Windows, this guard
/// duplicates the console input handle and saves/restores the exact Win32
/// console input-mode `DWORD` so unrelated console flags stay intact.
///
/// # Examples
///
/// ```rust,no_run
/// use ripht_terminal::{RawMode, TerminalControlError};
///
/// fn run_interactive() -> Result<(), TerminalControlError> {
///     let mut raw = RawMode::enable()?;
///     assert!(raw.is_active());
///
///     // Temporarily hand the terminal back to a child process or suspension.
///     raw.restore()?;
///     raw.reenter()?;
///
///     // Dropping `raw` restores cooked mode automatically.
///     Ok(())
/// }
/// ```
#[must_use = "dropping the guard immediately restores raw mode"]
pub struct RawMode {
    lease: TerminalLease,
    drop_handled: bool,
    #[cfg(unix)]
    active: bool,
    #[cfg(windows)]
    mode: sys::WindowsInputMode,
}

impl RawMode {
    /// Saves the current terminal mode and turns raw mode on.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalControlError::AlreadyOwned`] if another guard holds
    /// raw mode, [`TerminalControlError::Poisoned`] if an earlier guard failed
    /// to restore on drop, [`TerminalControlError::ExternalRawMode`] if raw
    /// mode is already active outside this crate, or
    /// [`TerminalControlError::Backend`] on an OS error.
    pub fn enable() -> Result<Self, TerminalControlError> {
        Self::enable_with_input(false, false)
    }

    pub(crate) fn enable_with_input(
        window_events: bool,
        mouse: bool,
    ) -> Result<Self, TerminalControlError> {
        TerminalLease::ensure_available()?;

        if crossterm::terminal::is_raw_mode_enabled()? {
            return Err(TerminalControlError::ExternalRawMode);
        }

        let lease = TerminalLease::acquire()?;

        if crossterm::terminal::is_raw_mode_enabled()? {
            return Err(TerminalControlError::ExternalRawMode);
        }

        #[cfg(unix)]
        {
            let _ = (window_events, mouse);
            crossterm::terminal::enable_raw_mode()?;

            Ok(Self {
                lease,
                drop_handled: false,
                active: true,
            })
        }

        #[cfg(windows)]
        {
            let mode = sys::WindowsInputMode::activate(window_events, mouse)?;

            Ok(Self {
                lease,
                drop_handled: false,
                mode,
            })
        }
    }

    /// Returns `true` while raw mode is currently enabled through this guard.
    pub fn is_active(&self) -> bool {
        #[cfg(unix)]
        {
            self.active
        }

        #[cfg(windows)]
        {
            self.mode.is_active()
        }
    }

    #[cfg(windows)]
    pub(crate) fn correct_event(
        &self,
        event: crate::TerminalEvent,
    ) -> Result<crate::TerminalEvent, TerminalControlError> {
        self.mode.correct_event(event).map_err(Into::into)
    }

    /// Restores the saved terminal mode while keeping ownership of the lease.
    ///
    /// Calling `restore` when raw mode is already restored is a no-op. If
    /// restoration fails, the guard stays active so you (or [`Drop`]) can try
    /// again.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalControlError::Backend`] when the OS fails to restore
    /// the terminal mode.
    pub fn restore(&mut self) -> Result<(), TerminalControlError> {
        #[cfg(unix)]
        if self.active {
            crossterm::terminal::disable_raw_mode()?;
            self.active = false;
        }

        #[cfg(windows)]
        self.mode.restore()?;

        Ok(())
    }

    /// Turns raw mode back on after a successful [`Self::restore`].
    ///
    /// Calling `reenter` when raw mode is already active is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalControlError::ExternalRawMode`] if something else
    /// enabled raw mode while this guard was restored, or
    /// [`TerminalControlError::Backend`] if enabling raw mode fails.
    pub fn reenter(&mut self) -> Result<(), TerminalControlError> {
        if !self.is_active() && crossterm::terminal::is_raw_mode_enabled()? {
            return Err(TerminalControlError::ExternalRawMode);
        }

        #[cfg(unix)]
        if !self.active {
            crossterm::terminal::enable_raw_mode()?;
            self.active = true;
        }

        #[cfg(windows)]
        self.mode.reenter()?;

        Ok(())
    }

    pub(crate) fn complete_owner_drop(&mut self, restored: bool) {
        if !restored {
            self.lease.poison();
        }

        self.drop_handled = true;
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if !self.drop_handled && self.restore().is_err() {
            self.lease.poison();
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_terminal_lease() {
    TERMINAL_LEASE.store(LEASE_IDLE, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisoned_lease_rejects_the_next_owner() {
        reset_terminal_lease();

        let mut lease = TerminalLease::acquire().expect("idle lease should be available");
        lease.poison();
        drop(lease);

        assert!(matches!(
            TerminalLease::acquire(),
            Err(TerminalControlError::Poisoned)
        ));

        reset_terminal_lease();
    }
}
