//! Thread-bound interactive terminal input session with wake support.
//!
//! [`TerminalInput`] pairs [`RawMode`] with optional reporting modes (mouse,
//! focus, bracketed paste, and progressive keyboard protocols) and reads
//! normalized [`TerminalEvent`] values through [`TerminalInput::wait`].
//!
//! Other threads can wake a blocked [`TerminalInput::wait`] call immediately
//! via [`TerminalInputWaker`] — for example when new output arrives over a
//! socket or when a shutdown signal fires — so the event loop never has to spin
//! on short polling timeouts.

use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::event::normalize_event;
#[cfg(any(unix, windows))]
use crate::sys;
use crate::{RawMode, TerminalControlError, TerminalEvent};

/// The longest one poll may take, about 49 days. Windows reserves the next value for `INFINITE`, and
/// macOS refuses a poll of more than about 1,157 days.
const LONGEST_POLL: Duration = Duration::from_millis(u32::MAX as u64 - 1);

bitflags::bitflags! {
    /// Optional terminal reporting modes enabled for a [`TerminalInput`] session.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct TerminalInputModes: u8 {
        /// Report mouse button presses, releases, drags, pointer motion, and
        /// scroll-wheel events.
        const MOUSE = 1 << 0;
        /// Report terminal window focus gained and focus lost events.
        const FOCUS = 1 << 1;
        /// Deliver pasted text as a single [`TerminalEvent::Paste`] instead of
        /// individual keystrokes (Unix only).
        const BRACKETED_PASTE = 1 << 2;
    }
}

bitflags::bitflags! {
    /// Progressive keyboard-protocol flags (Kitty keyboard protocol) for Unix
    /// terminals that support them.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct KeyboardEnhancementFlags: u8 {
        /// Distinguish Escape from Alt-modified and CSI-encoded keys.
        const DISAMBIGUATE_ESCAPE_CODES = 1 << 0;
        /// Report key press, repeat, and release transitions separately.
        const REPORT_EVENT_TYPES = 1 << 1;
        /// Report shifted and base-layout key representations alongside the
        /// primary character.
        const REPORT_ALTERNATE_KEYS = 1 << 2;
        /// Report every key (including plain characters) as an escape sequence.
        const REPORT_ALL_KEYS_AS_ESCAPE_CODES = 1 << 3;
    }
}

/// Configuration passed to [`TerminalInput::open`] to choose which extra input
/// reporting modes to enable alongside raw mode.
///
/// By default ([`TerminalInputConfig::default`]), only keyboard and window
/// resize events are enabled.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalInputConfig {
    modes: TerminalInputModes,
    keyboard: KeyboardEnhancementFlags,
}

impl TerminalInputConfig {
    /// Creates an input configuration from explicit mode and keyboard flag sets.
    pub const fn new(modes: TerminalInputModes, keyboard: KeyboardEnhancementFlags) -> Self {
        Self { modes, keyboard }
    }

    /// Returns the requested mouse, focus, and bracketed-paste modes.
    pub const fn modes(self) -> TerminalInputModes {
        self.modes
    }

    /// Returns the requested progressive keyboard enhancement flags.
    pub const fn keyboard(self) -> KeyboardEnhancementFlags {
        self.keyboard
    }

    /// Enables mouse button, motion, and wheel reporting.
    pub fn mouse_capture(mut self) -> Self {
        self.modes.insert(TerminalInputModes::MOUSE);
        self
    }

    /// Enables terminal focus gained/lost events.
    pub fn focus_events(mut self) -> Self {
        self.modes.insert(TerminalInputModes::FOCUS);
        self
    }

    /// Enables bracketed-paste events (Unix only; returns
    /// [`TerminalInputError::Unsupported`] on Windows).
    pub fn bracketed_paste(mut self) -> Self {
        self.modes.insert(TerminalInputModes::BRACKETED_PASTE);
        self
    }

    /// Sets progressive keyboard enhancement flags (Unix only; non-empty flags
    /// return [`TerminalInputError::Unsupported`] on Windows).
    pub fn keyboard_enhancements(mut self, flags: KeyboardEnhancementFlags) -> Self {
        self.keyboard = flags;
        self
    }
}

/// An input-reporting mode that cannot be enabled on the current operating
/// system.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum UnsupportedInputMode {
    /// Bracketed-paste mode is not supported on Windows consoles.
    BracketedPaste,
    /// Progressive keyboard enhancements are not supported on Windows consoles.
    KeyboardEnhancement,
}

/// Current lifecycle state of a [`TerminalInput`] session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalInputState {
    /// Raw mode and all requested reporting modes are active and ready for
    /// [`TerminalInput::wait`].
    Active,
    /// Saved terminal modes have been restored; call [`TerminalInput::resume`]
    /// to re-enter raw input.
    Suspended,
    /// A restoration step failed; call [`TerminalInput::suspend`] again to
    /// retry cleanup.
    RestorationPending,
}

/// Outcome returned by [`TerminalInput::wait`].
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalInputWait {
    /// One normalized keyboard, mouse, focus, paste, or resize event arrived.
    Event(TerminalEvent),
    /// [`TerminalInputWaker::wake`] was called. `Woken` can also come without a
    /// wake, for example while a long paste is still arriving.
    Woken,
    /// The optional deadline passed, and no event or wake was waiting.
    Deadline,
}

/// Thread-safe, cloneable handle that wakes a [`TerminalInput::wait`] call.
///
/// Obtain a waker with [`TerminalInput::waker`] and move it to any background
/// thread (such as a socket reader or signal watcher) that needs to interrupt
/// an idle terminal wait without injecting a fake keystroke.
#[derive(Clone, Debug)]
pub struct TerminalInputWaker {
    poll: crossterm::event::PollWaker,
    /// Tells a wake from a timeout, which the poll answers alike.
    woken: Arc<AtomicBool>,
}

impl TerminalInputWaker {
    /// Wakes the owning [`TerminalInput::wait`] call immediately, causing it to
    /// return [`TerminalInputWait::Woken`].
    ///
    /// If the terminal thread is not currently inside `wait`, the next `wait`
    /// call wakes immediately. Any number of calls before it count as one wake.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalInputError::Backend`] if the platform wake primitive
    /// fails.
    pub fn wake(&self) -> Result<(), TerminalInputError> {
        // One wake is enough, and the poll fails when too many are waiting.
        if self.woken.swap(true, Ordering::Release) {
            return Ok(());
        }

        self.poll.wake().map_err(|error| {
            self.woken.store(false, Ordering::Release);

            error.into()
        })
    }
}

/// Error returned while opening, reading, suspending, or resuming
/// [`TerminalInput`].
#[derive(Debug)]
#[non_exhaustive]
pub enum TerminalInputError {
    /// Another [`RawMode`] or [`TerminalInput`] guard already owns raw mode in
    /// this process.
    AlreadyOwned,
    /// A prior guard failed to restore terminal state during `Drop`, poisoning
    /// the process-wide lease.
    Poisoned,
    /// Raw mode was already enabled outside `ripht-terminal`.
    ExternalRawMode,
    /// On Unix, enabling extra reporting modes requires a `control` writer
    /// attached to a real terminal rather than a pipe or file.
    ControlNotTerminal,
    /// On Windows, mouse capture requires process stdout to be an attached
    /// console so coordinates can be mapped to the visible window.
    MouseOutputNotTerminal,
    /// A requested mode in [`TerminalInputConfig`] is not supported on this
    /// platform.
    Unsupported(UnsupportedInputMode),
    /// The operation is not allowed in the session's current
    /// [`TerminalInputState`] (for example calling `wait` while suspended, or
    /// `resume` while restoration is pending).
    InvalidState(TerminalInputState),
    /// The underlying operating-system or terminal backend call failed.
    Backend(io::Error),
}

impl fmt::Display for TerminalInputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyOwned => formatter.write_str("terminal state is already owned"),
            Self::Poisoned => {
                formatter.write_str("terminal state is poisoned after failed restoration")
            }
            Self::ExternalRawMode => {
                formatter.write_str("raw mode is already active outside Ripht")
            }
            Self::ControlNotTerminal => {
                formatter.write_str("terminal input modes require an attached control writer")
            }
            Self::MouseOutputNotTerminal => formatter
                .write_str("Windows mouse input requires process standard output to be a console"),
            Self::Unsupported(UnsupportedInputMode::BracketedPaste) => {
                formatter.write_str("bracketed paste events are unsupported on this platform")
            }
            Self::Unsupported(UnsupportedInputMode::KeyboardEnhancement) => formatter
                .write_str("progressive keyboard enhancement is unsupported on this platform"),
            Self::InvalidState(state) => {
                let description = match state {
                    TerminalInputState::Active => "active",
                    TerminalInputState::Suspended => "suspended",
                    TerminalInputState::RestorationPending => "waiting for restoration",
                };
                write!(formatter, "terminal input is {description}")
            }
            Self::Backend(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for TerminalInputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend(error) => error.source(),
            _ => None,
        }
    }
}

impl From<io::Error> for TerminalInputError {
    fn from(error: io::Error) -> Self {
        Self::Backend(error)
    }
}

impl From<TerminalControlError> for TerminalInputError {
    fn from(error: TerminalControlError) -> Self {
        match error {
            TerminalControlError::AlreadyOwned => Self::AlreadyOwned,
            TerminalControlError::Poisoned => Self::Poisoned,
            TerminalControlError::ExternalRawMode => Self::ExternalRawMode,
            TerminalControlError::Backend(error) => Self::Backend(error),
        }
    }
}

/// Thread-bound interactive terminal input session.
///
/// `TerminalInput` owns a [`RawMode`] guard plus every reporting mode requested
/// in [`TerminalInputConfig`], and restores all of them automatically when
/// dropped. Because underlying terminal input state is thread-bound, a
/// `TerminalInput` is `!Send` and `!Sync`: open, read, suspend, resume, and
/// drop it on the same thread. To wake [`Self::wait`] from another thread,
/// clone a [`TerminalInputWaker`] via [`Self::waker`].
///
/// On Windows, the event backend reads the process's standard input and output
/// handles, so both must remain stable while the session is active, and mouse
/// capture requires standard output to stay attached to a console so buffer
/// coordinates can be translated to visible window coordinates.
///
/// # Examples
///
/// ```rust,no_run
/// use std::io;
/// use std::time::{Duration, Instant};
/// use ripht_terminal::{
///     TerminalEvent, TerminalInput, TerminalInputConfig, TerminalInputError,
///     TerminalInputWait, TerminalKeyCode, TerminalNamedKey,
/// };
///
/// fn read_until_escape() -> Result<(), TerminalInputError> {
///     let mut input = TerminalInput::open(TerminalInputConfig::default(), io::stdout())?;
///     let _waker = input.waker(); // Share with another thread if you need external wakes.
///
///     loop {
///         let deadline = Instant::now() + Duration::from_secs(1);
///         match input.wait(Some(deadline))? {
///             TerminalInputWait::Event(TerminalEvent::Key(key))
///                 if key.code() == TerminalKeyCode::Named(TerminalNamedKey::Escape) =>
///             {
///                 break;
///             }
///             TerminalInputWait::Event(_) | TerminalInputWait::Woken | TerminalInputWait::Deadline => {}
///             _ => {}
///         }
///     }
///
///     Ok(())
/// }
/// ```
#[must_use = "dropping the session immediately restores terminal state"]
pub struct TerminalInput {
    raw: RawMode,
    config: TerminalInputConfig,
    state: TerminalInputState,
    waker: TerminalInputWaker,
    #[cfg(unix)]
    control: Box<dyn Write>,
    #[cfg(unix)]
    modes: sys::unix::UnixInputModes,
    /// Alt codes typed on a Windows console, which arrive only as releases.
    #[cfg(windows)]
    alt_codes: crate::alt_code::AltCodes,
    thread_bound: PhantomData<Rc<()>>,
}

impl TerminalInput {
    /// Enables raw mode and any requested input-reporting modes for this
    /// session.
    ///
    /// On Unix, `control` receives the escape sequences that enable and disable
    /// extra reporting modes (typically `std::io::stdout()`). When extra modes
    /// are requested, `control` must be attached to a terminal.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalInputError::Unsupported`] for Windows bracketed-paste
    /// or progressive keyboard requests,
    /// [`TerminalInputError::ControlNotTerminal`] when Unix control sequences
    /// would be written to a redirected writer,
    /// [`TerminalInputError::MouseOutputNotTerminal`] when Windows mouse
    /// capture cannot query process standard output, or a raw-mode/backend
    /// error.
    pub fn open<W>(config: TerminalInputConfig, control: W) -> Result<Self, TerminalInputError>
    where
        W: IsTerminal + Write + 'static,
    {
        ensure_supported_config(config)?;

        #[cfg(unix)]
        if needs_control_terminal(config) && !control.is_terminal() {
            return Err(TerminalInputError::ControlNotTerminal);
        }

        let mouse = config.modes().contains(TerminalInputModes::MOUSE);
        #[cfg(windows)]
        if mouse && !sys::is_standard_output_console() {
            return Err(TerminalInputError::MouseOutputNotTerminal);
        }
        let raw = RawMode::enable_with_input(true, mouse)?;
        let waker = TerminalInputWaker {
            poll: crossterm::event::poll_waker()?,
            woken: Arc::default(),
        };

        #[cfg(unix)]
        let mut input = Self {
            raw,
            config,
            state: TerminalInputState::Active,
            waker,
            control: Box::new(control),
            modes: sys::unix::UnixInputModes::new(),
            thread_bound: PhantomData,
        };

        #[cfg(windows)]
        let input = {
            let _ = control;

            Self {
                raw,
                config,
                state: TerminalInputState::Active,
                waker,
                alt_codes: crate::alt_code::AltCodes::default(),
                thread_bound: PhantomData,
            }
        };

        #[cfg(unix)]
        input.modes.activate(input.control.as_mut(), input.config)?;

        Ok(input)
    }

    /// Returns `true` when raw input and all requested reporting modes are
    /// currently active.
    pub fn is_active(&self) -> bool {
        self.state == TerminalInputState::Active
    }

    /// Returns the session's current lifecycle state.
    pub const fn state(&self) -> TerminalInputState {
        self.state
    }

    /// Returns a cloneable, thread-safe handle that wakes [`Self::wait`].
    pub fn waker(&self) -> TerminalInputWaker {
        self.waker.clone()
    }

    /// Blocks until a terminal event arrives, [`TerminalInputWaker::wake`] is
    /// called, or `deadline` passes. It can also return
    /// [`TerminalInputWait::Woken`] without a wake.
    ///
    /// Pass `None` to wait indefinitely until an event or external wake arrives.
    /// When `deadline` has already passed, the call does not block and still
    /// returns an event or a wake that is waiting.
    /// On Windows, non-ASCII characters typed with numpad Alt codes arrive as a
    /// [`TerminalKeyEventKind::Press`](crate::TerminalKeyEventKind::Press) with
    /// no matching release.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalInputError::InvalidState`] if the session is suspended
    /// or has pending restoration, or [`TerminalInputError::Backend`] if
    /// polling, reading, or Windows coordinate adjustment fails.
    pub fn wait(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<TerminalInputWait, TerminalInputError> {
        if !self.is_active() {
            return Err(TerminalInputError::InvalidState(self.state));
        }

        loop {
            let started = Instant::now();
            let longest = started + LONGEST_POLL;
            let poll_end = deadline.map_or(longest, |deadline| deadline.min(longest));
            let timeout = poll_end.saturating_duration_since(started);
            let available = match crossterm::event::poll(timeout) {
                Ok(available) => available,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    return Ok(TerminalInputWait::Woken);
                }
                Err(error) => return Err(error.into()),
            };
            if !available {
                let woken = self.waker.woken.swap(false, Ordering::Acquire);

                match outcome_without_event(woken, Instant::now(), poll_end, deadline) {
                    Some(outcome) => return Ok(outcome),
                    None => continue,
                }
            }

            let event = match crossterm::event::read() {
                Ok(event) => normalize_event(event),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    return Ok(TerminalInputWait::Woken);
                }
                Err(error) => return Err(error.into()),
            };
            #[cfg(windows)]
            let event = self.alt_codes.admit(self.raw.correct_event(event)?);
            let unrequested_focus =
                matches!(event, TerminalEvent::FocusGained | TerminalEvent::FocusLost)
                    && !self.config.modes().contains(TerminalInputModes::FOCUS);

            if !unrequested_focus {
                return Ok(TerminalInputWait::Event(event));
            }
        }
    }

    /// Restores reporting modes and raw mode so the process can suspend or hand
    /// the terminal to a child process.
    ///
    /// Every cleanup step is attempted even if an earlier step fails. On
    /// failure, the session enters [`TerminalInputState::RestorationPending`]
    /// so you can retry cleanup by calling `suspend` again. Dropping a session
    /// after `suspend` succeeds performs no further terminal I/O.
    ///
    /// When suspending your own process on Unix after `suspend()`, raise
    /// `SIGTSTP` or `SIGSTOP` on the calling thread (`raise`), not
    /// `kill(getpid(), ...)`: a process-wide stop can be delivered to another
    /// thread while this thread continues straight into [`Self::resume`]. If
    /// the calling thread currently blocks `SIGTSTP`, unblock it first or raise
    /// `SIGSTOP`.
    ///
    /// # Errors
    ///
    /// Returns the first error encountered after attempting all cleanup steps.
    pub fn suspend(&mut self) -> Result<(), TerminalInputError> {
        if self.state == TerminalInputState::Suspended {
            return Ok(());
        }

        let result = self.restore_modes();
        self.state = if result.is_ok() {
            TerminalInputState::Suspended
        } else {
            TerminalInputState::RestorationPending
        };

        result
    }

    fn restore_modes(&mut self) -> Result<(), TerminalInputError> {
        #[cfg(unix)]
        let mode_error = self.modes.restore(self.control.as_mut()).err();
        #[cfg(windows)]
        let mode_error: Option<io::Error> = None;

        let raw_error = self.raw.suspend().err().map(TerminalInputError::from);

        mode_error
            .map(TerminalInputError::Backend)
            .or(raw_error)
            .map_or(Ok(()), Err)
    }

    /// Re-enables raw mode and requested reporting modes after a successful
    /// [`Self::suspend`].
    ///
    /// If re-enabling a reporting mode fails on Unix, this method rolls back
    /// the partial activation so the session returns to
    /// [`TerminalInputState::Suspended`] (or
    /// [`TerminalInputState::RestorationPending`] if rollback also fails).
    ///
    /// # Errors
    ///
    /// Returns [`TerminalInputError::InvalidState`] if restoration is still
    /// pending, [`TerminalInputError::ExternalRawMode`] if something else
    /// enabled raw mode in the meantime, or [`TerminalInputError::Backend`] on
    /// an OS or write error.
    pub fn resume(&mut self) -> Result<(), TerminalInputError> {
        if self.is_active() {
            return Ok(());
        }

        if self.state == TerminalInputState::RestorationPending {
            return Err(TerminalInputError::InvalidState(self.state));
        }

        self.raw.resume()?;
        #[cfg(windows)]
        self.alt_codes.reset();

        #[cfg(unix)]
        if let Err(error) = self.modes.activate(self.control.as_mut(), self.config) {
            let modes_restored = self.modes.restore(self.control.as_mut()).is_ok();
            let raw_restored = self.raw.suspend().is_ok();

            self.state = if modes_restored && raw_restored {
                TerminalInputState::Suspended
            } else {
                TerminalInputState::RestorationPending
            };

            return Err(TerminalInputError::Backend(error));
        }

        self.state = TerminalInputState::Active;

        Ok(())
    }
}

impl Drop for TerminalInput {
    fn drop(&mut self) {
        let restored = self.restore_modes().is_ok();

        self.raw.complete_owner_drop(restored);
    }
}

/// What a poll that found no event means for the wait, or `None` to poll again because only the
/// longest poll ran out.
fn outcome_without_event(
    woken: bool,
    now: Instant,
    poll_end: Instant,
    deadline: Option<Instant>,
) -> Option<TerminalInputWait> {
    if woken {
        return Some(TerminalInputWait::Woken);
    }

    if deadline.is_some_and(|deadline| now >= deadline) {
        return Some(TerminalInputWait::Deadline);
    }

    (now < poll_end).then_some(TerminalInputWait::Woken)
}

#[cfg(unix)]
fn needs_control_terminal(config: TerminalInputConfig) -> bool {
    !config.modes().is_empty() || !config.keyboard().is_empty()
}

fn ensure_supported_config(config: TerminalInputConfig) -> Result<(), TerminalInputError> {
    #[cfg(windows)]
    if config.modes().contains(TerminalInputModes::BRACKETED_PASTE) {
        return Err(TerminalInputError::Unsupported(
            UnsupportedInputMode::BracketedPaste,
        ));
    }

    #[cfg(windows)]
    if !config.keyboard().is_empty() {
        return Err(TerminalInputError::Unsupported(
            UnsupportedInputMode::KeyboardEnhancement,
        ));
    }

    let _ = config;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn a_backend_error_is_the_text_and_not_the_source() {
        let refused = || io::Error::other("the console refused the mode");
        let errors: [Box<dyn Error>; 2] = [
            TerminalControlError::Backend(refused()).into(),
            TerminalInputError::Backend(refused()).into(),
        ];

        for error in errors {
            assert_eq!(error.to_string(), "the console refused the mode");
            assert!(error.source().is_none(), "{error}");
        }
    }

    #[test]
    fn only_the_longest_poll_running_out_polls_again() {
        let poll_end = Instant::now() + LONGEST_POLL;
        let later = poll_end + Duration::from_secs(1);
        let earlier = poll_end - Duration::from_secs(1);

        for deadline in [None, Some(later)] {
            assert_eq!(
                outcome_without_event(false, poll_end, poll_end, deadline),
                None
            );
            assert_eq!(
                outcome_without_event(true, poll_end, poll_end, deadline),
                Some(TerminalInputWait::Woken)
            );
            assert_eq!(
                outcome_without_event(false, earlier, poll_end, deadline),
                Some(TerminalInputWait::Woken)
            );
        }

        assert_eq!(
            outcome_without_event(false, later, poll_end, Some(later)),
            Some(TerminalInputWait::Deadline)
        );
    }
}
