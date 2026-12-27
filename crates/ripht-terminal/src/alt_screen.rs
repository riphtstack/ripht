//! Single-owner alternate-screen guard with automatic restoration on drop.
//!
//! Full-screen terminal programs draw on the terminal's alternate screen buffer
//! so the user's shell scrollback reappears intact when the program exits.
//! [`AltScreen`] switches into that buffer and leaves it automatically on drop,
//! including during panics.
//!
//! Its single-owner lease is separate from [`RawMode`](crate::RawMode)'s lease
//! because full-screen programs hold both at the same time.

use std::io::{self, Write};
use std::sync::atomic::{AtomicU8, Ordering};

use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};

use crate::raw_mode::TerminalControlError;

const LEASE_IDLE: u8 = 0;
const LEASE_OWNED: u8 = 1;
const LEASE_POISONED: u8 = 2;

/// Ownership of the alternate screen. It mirrors the process's one controlling terminal.
static ALT_SCREEN_LEASE: AtomicU8 = AtomicU8::new(LEASE_IDLE);

/// Single-owner lease for the alternate screen, independent of `raw_mode`'s lease so both can be
/// held at the same time.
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

/// Guard that switches to the terminal's alternate screen buffer and leaves it
/// automatically on drop.
///
/// Dropping the guard restores the user's normal screen buffer during ordinary
/// return, `?` error return, and panic unwinding. Call [`Self::leave`] before
/// suspending the process and [`Self::reenter`] once resumed. If leaving fails
/// during [`Drop`], the process-wide alternate-screen lease is poisoned so
/// another guard cannot overwrite uncertain screen state.
///
/// # Pairing with [`RawMode`](crate::RawMode)
///
/// `AltScreen` uses a separate lease from [`RawMode`](crate::RawMode), so a
/// full-screen UI can hold both at once. Always enter `AltScreen` **after**
/// enabling `RawMode`: Rust drops local variables in reverse order, which
/// leaves the alternate screen first and restores raw mode second.
///
/// # Signals and abrupt exits
///
/// Like [`RawMode`](crate::RawMode), `AltScreen` installs no signal handlers
/// and must not be restored directly inside an OS signal handler. Exits that
/// skip destructors (`SIGKILL`, [`std::process::abort`],
/// [`std::process::exit`]) cannot leave the alternate screen.
///
/// # Examples
///
/// ```rust,no_run
/// use ripht_terminal::{AltScreen, RawMode, TerminalControlError, TerminalOutput};
///
/// fn run_fullscreen() -> Result<(), TerminalControlError> {
///     let _raw = RawMode::enable()?;
///     let mut screen = AltScreen::enter()?;
///
///     let mut out = TerminalOutput::default();
///     out.clear_screen()?;
///     out.write_all(b"Hello from the alternate screen\r\n")?;
///
///     // Temporarily return to the main screen, then switch back.
///     screen.leave()?;
///     screen.reenter()?;
///
///     // `_raw` drops after `screen`, leaving the alternate screen before restoring raw mode.
///     Ok(())
/// }
/// ```
#[must_use = "dropping the guard immediately leaves the alternate screen"]
pub struct AltScreen {
    lease: AltScreenLease,
    active: bool,
}

impl AltScreen {
    /// Switches the terminal to its alternate screen buffer.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalControlError::AlreadyOwned`] if another `AltScreen`
    /// guard is active, [`TerminalControlError::Poisoned`] if an earlier guard
    /// failed to leave on drop, or [`TerminalControlError::Backend`] if writing
    /// the escape sequence fails.
    pub fn enter() -> Result<Self, TerminalControlError> {
        let lease = AltScreenLease::acquire()?;
        emit(write_enter)?;

        Ok(Self {
            lease,
            active: true,
        })
    }

    /// Returns `true` while the alternate screen is active through this guard.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Leaves the alternate screen buffer while keeping ownership of the lease.
    ///
    /// Calling `leave` when already on the main screen is a no-op. If writing
    /// fails, the guard stays active so you (or [`Drop`]) can retry it.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalControlError::Backend`] when writing the leave
    /// sequence fails.
    pub fn leave(&mut self) -> Result<(), TerminalControlError> {
        if self.active {
            emit(write_leave)?;
            self.active = false;
        }

        Ok(())
    }

    /// Re-enters the alternate screen buffer after a successful [`Self::leave`].
    ///
    /// Calling `reenter` when already on the alternate screen is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalControlError::Backend`] when writing the enter
    /// sequence fails.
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
