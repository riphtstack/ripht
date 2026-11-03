use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU8, Ordering};

#[cfg(windows)]
use crate::sys;

const LEASE_IDLE: u8 = 0;
const LEASE_OWNED: u8 = 1;
const LEASE_POISONED: u8 = 2;

/// It mirrors the process's one controlling terminal.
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

/// Error while acquiring or changing owned terminal state.
#[derive(Debug)]
#[non_exhaustive]
pub enum TerminalControlError {
    /// Another Ripht guard owns terminal state.
    AlreadyOwned,
    /// A prior guard was dropped without restoring terminal state.
    Poisoned,
    /// Raw mode was already active outside the Ripht ownership lease.
    ExternalRawMode,
    /// The terminal backend rejected the operation.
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

/// Owned cross-platform raw-mode restoration guard.
///
/// Crossterm supplies portable raw-mode detection and Unix transitions.
/// Windows transitions preserve and restore the exact console input-mode
/// `DWORD` through a duplicated Win32 handle.
///
/// Dropping the guard restores terminal state during ordinary return, error
/// return, and panic unwinding. Call [`Self::restore`] before suspension and
/// [`Self::reenter`] after continuation. A failed explicit restoration remains
/// retryable while the guard lives. An unrecovered drop poisons the process-wide
/// terminal lease so another guard cannot overwrite uncertain state.
///
/// This guard installs no signal handlers. Signal handlers must notify normal
/// thread context, where [`Self::restore`] can safely lock and perform I/O. Do
/// not call restoration APIs directly from an asynchronous operating-system
/// signal handler. `SIGKILL`, `std::process::abort`, `std::process::exit`, and
/// other paths that skip destructors cannot restore terminal state.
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
    /// Captures terminal state and enables raw mode.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, poison, external-mode, or backend error.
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

    /// Returns whether raw mode is currently active through this guard.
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

    /// Restores captured terminal state.
    ///
    /// A failed attempt leaves the guard active so the caller or [`Drop`] can
    /// retry it.
    ///
    /// # Errors
    ///
    /// Returns the terminal-control error when restoration fails.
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

    /// Reapplies raw mode after successful restoration.
    ///
    /// # Errors
    ///
    /// Returns the terminal-control error when raw mode cannot be reapplied.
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
