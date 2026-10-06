//! Cross-platform alternate-screen restoration guard.
//!
//! Entering switches the terminal to its alternate screen buffer; dropping the guard switches back,
//! including during panic unwinding. The alternate screen is orthogonal to raw mode, so this guard
//! owns its own single-owner lease rather than sharing the raw-mode lease — a full-screen prompt holds
//! both at once. Sequences are emitted through crossterm, so the ANSI control codes never live here.

use std::io::{self, Write};
use std::sync::atomic::{AtomicU8, Ordering};

use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};

use crate::raw_mode::TerminalControlError;

const LEASE_IDLE: u8 = 0;
const LEASE_OWNED: u8 = 1;
const LEASE_POISONED: u8 = 2;

/// It mirrors the process's one controlling terminal.
static ALT_SCREEN_LEASE: AtomicU8 = AtomicU8::new(LEASE_IDLE);

/// Single-owner lease for the alternate screen, separate from the raw-mode lease so the two orthogonal
/// terminal states can be held at once. Mirrors `raw_mode`'s `TerminalLease`; kept as its own copy
/// rather than a shared generic until a third owner would justify extracting one.
struct AltScreenLease {
    release_state: u8,
}

impl AltScreenLease {
    fn acquire() -> Result<Self, TerminalControlError> {
        match ALT_SCREEN_LEASE.compare_exchange(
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
            Err(_) => unreachable!("alt-screen lease contains an invalid state"),
        }
    }

    fn poison(&mut self) {
        self.release_state = LEASE_POISONED;
    }
}

impl Drop for AltScreenLease {
    fn drop(&mut self) {
        ALT_SCREEN_LEASE.store(self.release_state, Ordering::Release);
    }
}

/// Owned cross-platform alternate-screen restoration guard.
///
/// Entering switches the terminal to its alternate screen buffer (crossterm `EnterAlternateScreen`);
/// dropping the guard switches back during ordinary return, error return, and panic unwinding. Call
/// [`Self::leave`] before suspension and [`Self::reenter`] after continuation. A failed restoration
/// poisons a process-wide alternate-screen lease so another guard cannot overwrite uncertain state.
///
/// The lease is distinct from the raw-mode lease, so a full-screen prompt can hold raw mode and the
/// alternate screen at once. Enter this guard AFTER a [`RawMode`](crate::RawMode) guard and let it drop
/// BEFORE — Rust's reverse drop order leaves the alternate screen before raw mode is restored, the
/// required last-in-first-out teardown.
///
/// This guard installs no signal handlers and is not async-signal-safe (see the crate root). Paths that
/// skip destructors, including `SIGKILL`, `std::process::abort`, and `std::process::exit`, cannot
/// restore the screen.
#[must_use = "dropping the guard immediately leaves the alternate screen"]
pub struct AltScreen {
    lease: AltScreenLease,
    active: bool,
}

impl AltScreen {
    /// Switches to the alternate screen buffer.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, poison, or backend error.
    pub fn enter() -> Result<Self, TerminalControlError> {
        let lease = AltScreenLease::acquire()?;
        emit(write_enter)?;

        Ok(Self {
            lease,
            active: true,
        })
    }

    /// Returns whether the alternate screen is currently active through this guard.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Leaves the alternate screen buffer.
    ///
    /// A failed attempt leaves the guard active so the caller or [`Drop`] can retry it.
    ///
    /// # Errors
    ///
    /// Returns the terminal-control error when leaving fails.
    pub fn leave(&mut self) -> Result<(), TerminalControlError> {
        if self.active {
            emit(write_leave)?;
            self.active = false;
        }

        Ok(())
    }

    /// Re-enters the alternate screen after a successful [`Self::leave`].
    ///
    /// # Errors
    ///
    /// Returns the terminal-control error when re-entry fails.
    pub fn reenter(&mut self) -> Result<(), TerminalControlError> {
        if !self.active {
            emit(write_enter)?;
            self.active = true;
        }

        Ok(())
    }
}

impl Drop for AltScreen {
    fn drop(&mut self) {
        if self.leave().is_err() {
            self.lease.poison();
        }
    }
}

/// Sends one sequence to standard output. On Unix it goes through [`crate::TerminalOutput`], so a
/// non-blocking fd 1 under backpressure still gets every byte — a leave that failed there would poison
/// the lease and strand the terminal on the alternate screen.
fn emit(sequence: fn(&mut Vec<u8>) -> io::Result<()>) -> io::Result<()> {
    let mut bytes = Vec::new();
    sequence(&mut bytes)?;

    #[cfg(unix)]
    {
        crate::TerminalOutput::default().write_all(&bytes)
    }
    #[cfg(not(unix))]
    {
        let mut stdout = io::stdout();
        stdout.write_all(&bytes)?;
        stdout.flush()
    }
}

fn write_enter<W: Write>(writer: &mut W) -> io::Result<()> {
    crossterm::queue!(writer, EnterAlternateScreen)?;
    writer.flush()
}

fn write_leave<W: Write>(writer: &mut W) -> io::Result<()> {
    crossterm::queue!(writer, LeaveAlternateScreen)?;
    writer.flush()
}

#[cfg(test)]
fn reset_alt_screen_lease() {
    ALT_SCREEN_LEASE.store(LEASE_IDLE, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisoned_lease_rejects_the_next_owner() {
        reset_alt_screen_lease();

        let mut lease = AltScreenLease::acquire().expect("idle lease should be available");
        lease.poison();
        drop(lease);

        assert!(matches!(
            AltScreenLease::acquire(),
            Err(TerminalControlError::Poisoned)
        ));

        reset_alt_screen_lease();
    }

    #[test]
    fn owned_lease_rejects_a_second_owner() {
        reset_alt_screen_lease();

        let first = AltScreenLease::acquire().expect("idle lease should be available");
        assert!(matches!(
            AltScreenLease::acquire(),
            Err(TerminalControlError::AlreadyOwned)
        ));
        drop(first);

        reset_alt_screen_lease();
    }

    #[test]
    fn enter_and_leave_emit_the_alternate_screen_sequences() {
        let mut buffer = Vec::new();
        write_enter(&mut buffer).expect("writing to a Vec is infallible");
        assert_eq!(buffer.as_slice(), b"\x1b[?1049h");

        buffer.clear();
        write_leave(&mut buffer).expect("writing to a Vec is infallible");
        assert_eq!(buffer.as_slice(), b"\x1b[?1049l");
    }
}
