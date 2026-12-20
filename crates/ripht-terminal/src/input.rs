use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::event::normalize_event;
#[cfg(any(unix, windows))]
use crate::sys;
use crate::{RawMode, TerminalControlError, TerminalEvent};

/// Longest portable finite wait before the platform-reserved Windows `INFINITE` value.
/// External wakes end it immediately; it is not a recurring input poll.
const INDEFINITE_WAIT: Duration = Duration::from_millis(u32::MAX as u64 - 1);

bitflags::bitflags! {
    /// Terminal input-reporting modes requested for one input session.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct TerminalInputModes: u8 {
        /// Report mouse buttons, motion, and wheel events.
        const MOUSE = 1 << 0;
        /// Report terminal focus changes.
        const FOCUS = 1 << 1;
        /// Deliver pasted text as one bracketed-paste event.
        const BRACKETED_PASTE = 1 << 2;
    }
}

bitflags::bitflags! {
    /// Progressive keyboard-reporting flags requested for one input session.
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct KeyboardEnhancementFlags: u8 {
        /// Report Escape distinctly from modified keys.
        const DISAMBIGUATE_ESCAPE_CODES = 1 << 0;
        /// Report press, repeat, and release event kinds.
        const REPORT_EVENT_TYPES = 1 << 1;
        /// Report alternate key representations.
        const REPORT_ALTERNATE_KEYS = 1 << 2;
        /// Report every key through an escape sequence.
        const REPORT_ALL_KEYS_AS_ESCAPE_CODES = 1 << 3;
    }
}

/// Requested behavior for one owned terminal input session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct TerminalInputConfig {
    modes: TerminalInputModes,
    keyboard: KeyboardEnhancementFlags,
}

impl TerminalInputConfig {
    /// Creates an input configuration from explicit mode sets.
    pub const fn new(modes: TerminalInputModes, keyboard: KeyboardEnhancementFlags) -> Self {
        Self { modes, keyboard }
    }

    /// Returns requested mouse, focus, and paste modes.
    pub const fn modes(self) -> TerminalInputModes {
        self.modes
    }

    /// Returns requested progressive keyboard flags.
    pub const fn keyboard(self) -> KeyboardEnhancementFlags {
        self.keyboard
    }

    /// Requests mouse button, motion, and wheel events.
    pub fn mouse_capture(mut self) -> Self {
        self.modes.insert(TerminalInputModes::MOUSE);
        self
    }

    /// Requests terminal focus events.
    pub fn focus_events(mut self) -> Self {
        self.modes.insert(TerminalInputModes::FOCUS);
        self
    }

    /// Requests bracketed-paste events.
    pub fn bracketed_paste(mut self) -> Self {
        self.modes.insert(TerminalInputModes::BRACKETED_PASTE);
        self
    }

    /// Requests progressive keyboard enhancements.
    pub fn keyboard_enhancements(mut self, flags: KeyboardEnhancementFlags) -> Self {
        self.keyboard = flags;
        self
    }
}

/// A terminal input capability that is unavailable on the current platform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum UnsupportedInputMode {
    /// Bracketed-paste events.
    BracketedPaste,
    /// Progressive keyboard enhancement.
    KeyboardEnhancement,
}

/// Current lifecycle state of an owned terminal input session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalInputState {
    /// Raw mode and requested reporting modes are active.
    Active,
    /// Captured terminal state has been restored.
    Suspended,
    /// A restoration stage failed and must be retried.
    RestorationPending,
}

/// Result of waiting for terminal input, an external wake, or a deadline.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalInputWait {
    /// One normalized terminal event is ready.
    Event(TerminalEvent),
    /// An external owner woke the input wait without inserting an event.
    Woken,
    /// The requested deadline elapsed.
    Deadline,
}

/// Cloneable handle that wakes the terminal input owner's current or next wait.
#[derive(Clone, Debug)]
pub struct TerminalInputWaker(crossterm::event::PollWaker);

impl TerminalInputWaker {
    /// Wakes the terminal input wait without inserting a synthetic event.
    ///
    /// # Errors
    ///
    /// Returns the backend error when the platform wake primitive fails.
    pub fn wake(&self) -> Result<(), TerminalInputError> {
        self.0.wake().map_err(Into::into)
    }
}

/// Error while acquiring or operating a terminal input session.
#[derive(Debug)]
#[non_exhaustive]
pub enum TerminalInputError {
    /// Another Ripht guard owns terminal state.
    AlreadyOwned,
    /// A prior guard was dropped without restoring terminal state.
    Poisoned,
    /// Raw mode was already active outside the Ripht ownership lease.
    ExternalRawMode,
    /// The control writer is redirected.
    ControlNotTerminal,
    /// Windows mouse input requires an attached process standard output.
    MouseOutputNotTerminal,
    /// The requested mode is unsupported on this platform.
    Unsupported(UnsupportedInputMode),
    /// The session cannot perform this operation in its current state.
    InvalidState(TerminalInputState),
    /// The terminal backend rejected the operation.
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
                write!(formatter, "terminal input is not active: {state:?}")
            }
            Self::Backend(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for TerminalInputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend(error) => Some(error),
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

/// One thread-bound terminal input session.
///
/// The session owns raw mode and every requested input-reporting mode. It must
/// be read, suspended, resumed, restored, and dropped on its creating thread.
/// On Windows, Crossterm reads the process standard input and output handles;
/// both must remain stable while the session is active. Mouse parsing requires
/// standard output to remain attached so buffer coordinates can be resolved.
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
    /// Acquires terminal input and enables requested reporting modes.
    ///
    /// # Errors
    ///
    /// Returns an unsupported error for Windows paste or progressive keyboard
    /// requests, [`TerminalInputError::ControlNotTerminal`] when Unix control
    /// sequences would be written to a redirected destination,
    /// [`TerminalInputError::MouseOutputNotTerminal`] when Windows mouse input
    /// cannot inspect process standard output, or a terminal-control error.
    pub fn open<W>(config: TerminalInputConfig, control: W) -> Result<Self, TerminalInputError>
    where
        W: IsTerminal + Write + 'static,
    {
        validate_input_config(config)?;

        #[cfg(unix)]
        if requires_control_terminal(config) && !control.is_terminal() {
            return Err(TerminalInputError::ControlNotTerminal);
        }

        let mouse = config.modes().contains(TerminalInputModes::MOUSE);
        #[cfg(windows)]
        if mouse && !sys::standard_output_is_console() {
            return Err(TerminalInputError::MouseOutputNotTerminal);
        }
        let raw = RawMode::enable_with_input(true, mouse)?;
        let waker = TerminalInputWaker(crossterm::event::poll_waker()?);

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

    /// Returns whether this session currently has raw input active.
    pub fn is_active(&self) -> bool {
        self.state == TerminalInputState::Active
    }

    /// Returns the session lifecycle state.
    pub const fn state(&self) -> TerminalInputState {
        self.state
    }

    /// Returns a handle that wakes this input session's current or next wait.
    pub fn waker(&self) -> TerminalInputWaker {
        self.waker.clone()
    }

    /// Waits for one normalized event, an external wake, or an optional deadline.
    ///
    /// On Windows, a character entered as an Alt code arrives as a press with no release.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalInputError::InvalidState`] unless the session is
    /// active, or the backend polling, read, or coordinate-correction error.
    pub fn wait(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<TerminalInputWait, TerminalInputError> {
        if !self.is_active() {
            return Err(TerminalInputError::InvalidState(self.state));
        }

        loop {
            let available = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(TerminalInputWait::Deadline);
                    }
                    match crossterm::event::poll(remaining) {
                        Ok(available) => available,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                            return Ok(TerminalInputWait::Woken);
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                None => match crossterm::event::poll(INDEFINITE_WAIT) {
                    Ok(available) => available,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        return Ok(TerminalInputWait::Woken);
                    }
                    Err(error) => return Err(error.into()),
                },
            };
            if !available {
                return Ok(match deadline {
                    Some(deadline) if Instant::now() >= deadline => TerminalInputWait::Deadline,
                    _ => TerminalInputWait::Woken,
                });
            }

            let event = match crossterm::event::read() {
                Ok(event) => normalize_event(event)?,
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

    /// Suspends input after restoring raw mode and reporting modes.
    ///
    /// Failed stages remain retryable, and every stage is attempted even when
    /// an earlier stage fails.
    ///
    /// A caller that then stops itself raises `SIGTSTP` or `SIGSTOP` on the
    /// calling thread (`raise`), not `kill(getpid(), …)`: a process-directed
    /// stop can land on another thread while this one runs on into
    /// [`resume`](Self::resume). A duplex handler's thread blocks `SIGTSTP`: unblock
    /// it there before raising it, or raise `SIGSTOP`.
    ///
    /// # Errors
    ///
    /// Returns the first terminal-control error after attempting all cleanup.
    pub fn suspend(&mut self) -> Result<(), TerminalInputError> {
        if self.state == TerminalInputState::Suspended {
            return Ok(());
        }

        let result = self.restore_inner();
        self.state = if result.is_ok() {
            TerminalInputState::Suspended
        } else {
            TerminalInputState::RestorationPending
        };

        result
    }

    /// Explicitly restores captured terminal state.
    ///
    /// The live session remains resumable through [`Self::resume`]. Dropping a
    /// successfully restored session performs no additional terminal changes.
    ///
    /// # Errors
    ///
    /// Returns the first terminal-control error after attempting all cleanup.
    pub fn restore(&mut self) -> Result<(), TerminalInputError> {
        self.suspend()
    }

    fn restore_inner(&mut self) -> Result<(), TerminalInputError> {
        #[cfg(unix)]
        let mode_error = self.modes.restore(self.control.as_mut()).err();
        #[cfg(windows)]
        let mode_error: Option<io::Error> = None;

        let raw_error = self.raw.restore().err().map(TerminalInputError::from);

        mode_error
            .map(TerminalInputError::Backend)
            .or(raw_error)
            .map_or(Ok(()), Err)
    }

    /// Resumes raw input and requested reporting modes.
    ///
    /// # Errors
    ///
    /// Returns the terminal-control error after attempting to roll back a
    /// partial activation.
    pub fn resume(&mut self) -> Result<(), TerminalInputError> {
        if self.is_active() {
            return Ok(());
        }

        if self.state == TerminalInputState::RestorationPending {
            return Err(TerminalInputError::InvalidState(self.state));
        }

        self.raw.reenter()?;
        #[cfg(windows)]
        self.alt_codes.reset();

        #[cfg(unix)]
        if let Err(error) = self.modes.activate(self.control.as_mut(), self.config) {
            let modes_restored = self.modes.restore(self.control.as_mut()).is_ok();
            let raw_restored = self.raw.restore().is_ok();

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
        let restored = self.restore_inner().is_ok();

        self.raw.complete_owner_drop(restored);
    }
}

#[cfg(unix)]
fn requires_control_terminal(config: TerminalInputConfig) -> bool {
    !config.modes().is_empty() || !config.keyboard().is_empty()
}

fn validate_input_config(config: TerminalInputConfig) -> Result<(), TerminalInputError> {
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
