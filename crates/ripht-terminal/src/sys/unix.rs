//! Unix escape-sequence input reporting modes.
//!
//! Tracks which optional reporting modes (mouse capture, focus events,
//! bracketed paste, and progressive keyboard enhancements) have been sent to
//! the terminal so [`UnixInputModes::restore`] disables them in exact reverse
//! order and leaves any failed step retryable.

use std::io::{self, Write};

use crossterm::ExecutableCommand;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags as CrosstermKeyboardFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};

use crate::{KeyboardEnhancementFlags, TerminalInputConfig, TerminalInputModes};

/// Tracks active Unix input-reporting modes so restoration disables them in
/// reverse activation order.
pub(crate) struct UnixInputModes {
    keyboard: bool,
    modes: TerminalInputModes,
}

impl UnixInputModes {
    /// Creates an empty tracker with no reporting modes enabled.
    pub(crate) fn new() -> Self {
        Self {
            keyboard: false,
            modes: TerminalInputModes::empty(),
        }
    }

    /// Emits escape sequences on `control` to enable every mode requested in
    /// `config`.
    ///
    /// Each flag is recorded before its write so a partial failure still knows
    /// which modes to disable during rollback.
    pub(crate) fn activate(
        &mut self,
        control: &mut dyn Write,
        config: TerminalInputConfig,
    ) -> io::Result<()> {
        if config.modes().contains(TerminalInputModes::MOUSE) {
            self.modes.insert(TerminalInputModes::MOUSE);
            control.execute(EnableMouseCapture)?;
        }

        if config.modes().contains(TerminalInputModes::FOCUS) {
            self.modes.insert(TerminalInputModes::FOCUS);
            control.execute(EnableFocusChange)?;
        }

        if config.modes().contains(TerminalInputModes::BRACKETED_PASTE) {
            self.modes.insert(TerminalInputModes::BRACKETED_PASTE);
            control.execute(EnableBracketedPaste)?;
        }

        if !config.keyboard().is_empty() {
            let flags = keyboard_flags(config.keyboard());

            self.keyboard = true;
            control.execute(PushKeyboardEnhancementFlags(flags))?;
        }

        Ok(())
    }

    /// Disables all active modes in reverse activation order, attempting every
    /// step even if an earlier write fails and returning the first error.
    pub(crate) fn restore(&mut self, control: &mut dyn Write) -> io::Result<()> {
        let mut first_error = None;

        if self.keyboard {
            match control.execute(PopKeyboardEnhancementFlags) {
                Ok(_) => self.keyboard = false,
                Err(error) => first_error = Some(error),
            }
        }

        self.disable_mode(
            control,
            TerminalInputModes::BRACKETED_PASTE,
            DisableBracketedPaste,
            &mut first_error,
        );
        self.disable_mode(
            control,
            TerminalInputModes::FOCUS,
            DisableFocusChange,
            &mut first_error,
        );
        self.disable_mode(
            control,
            TerminalInputModes::MOUSE,
            DisableMouseCapture,
            &mut first_error,
        );

        first_error.map_or(Ok(()), Err)
    }

    fn disable_mode(
        &mut self,
        control: &mut dyn Write,
        mode: TerminalInputModes,
        command: impl crossterm::Command,
        first_error: &mut Option<io::Error>,
    ) {
        if !self.modes.contains(mode) {
            return;
        }

        match control.execute(command) {
            Ok(_) => self.modes.remove(mode),
            Err(error) if first_error.is_none() => *first_error = Some(error),
            Err(_) => {}
        }
    }

    #[cfg(test)]
    fn is_active(&self) -> bool {
        self.keyboard || !self.modes.is_empty()
    }
}

fn keyboard_flags(flags: KeyboardEnhancementFlags) -> CrosstermKeyboardFlags {
    let mut backend = CrosstermKeyboardFlags::empty();

    if flags.contains(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES) {
        backend.insert(CrosstermKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES);
    }

    if flags.contains(KeyboardEnhancementFlags::REPORT_EVENT_TYPES) {
        backend.insert(CrosstermKeyboardFlags::REPORT_EVENT_TYPES);
    }

    if flags.contains(KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS) {
        backend.insert(CrosstermKeyboardFlags::REPORT_ALTERNATE_KEYS);
    }

    if flags.contains(KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES) {
        backend.insert(CrosstermKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);
    }

    backend
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENABLE_ALL: &[u8] = concat!(
        "\x1b[?1000h",
        "\x1b[?1002h",
        "\x1b[?1003h",
        "\x1b[?1015h",
        "\x1b[?1006h",
        "\x1b[?1004h",
        "\x1b[?2004h",
        "\x1b[>3u",
    )
    .as_bytes();
    const DISABLE_ALL_REVERSED: &[u8] = concat!(
        "\x1b[<1u",
        "\x1b[?2004l",
        "\x1b[?1004l",
        "\x1b[?1006l",
        "\x1b[?1015l",
        "\x1b[?1003l",
        "\x1b[?1002l",
        "\x1b[?1000l",
    )
    .as_bytes();

    struct FailOnce {
        failed: bool,
    }

    impl Write for FailOnce {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !self.failed {
                self.failed = true;

                return Err(io::Error::other("requested write failure"));
            }

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn all_modes_emit_exact_activation_and_reverse_restoration_sequences() {
        let config = TerminalInputConfig::default()
            .mouse_capture()
            .focus_events()
            .bracketed_paste()
            .keyboard_enhancements(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES,
            );
        let mut modes = UnixInputModes::new();
        let mut activation = Vec::new();

        modes
            .activate(&mut activation, config)
            .expect("activation writer should accept every sequence");
        assert_eq!(activation, ENABLE_ALL);

        let mut restoration = Vec::new();
        modes
            .restore(&mut restoration)
            .expect("restoration writer should accept every sequence");
        assert_eq!(restoration, DISABLE_ALL_REVERSED);
        assert!(!modes.is_active());
    }

    #[test]
    fn partial_activation_remains_restorable() {
        let config = TerminalInputConfig::default().focus_events();
        let mut writer = FailOnce { failed: false };
        let mut modes = UnixInputModes::new();

        assert!(modes.activate(&mut writer, config).is_err());
        assert!(modes.is_active());
        assert!(modes.restore(&mut Vec::new()).is_ok());
        assert!(!modes.is_active());
    }

    #[test]
    fn partial_activation_and_failed_rollback_remain_retryable() {
        let config = TerminalInputConfig::default().focus_events();
        let mut activation = FailOnce { failed: false };
        let mut modes = UnixInputModes::new();

        assert!(modes.activate(&mut activation, config).is_err());

        let mut rollback = FailOnce { failed: false };

        assert!(modes.restore(&mut rollback).is_err());
        assert!(modes.is_active());
        assert!(modes.restore(&mut Vec::new()).is_ok());
        assert!(!modes.is_active());
    }

    #[test]
    fn failed_restore_can_be_retried() {
        let config = TerminalInputConfig::default().bracketed_paste();
        let mut modes = UnixInputModes::new();

        modes
            .activate(&mut Vec::new(), config)
            .expect("activation writer should accept escape sequence");

        let mut writer = FailOnce { failed: false };

        assert!(modes.restore(&mut writer).is_err());
        assert!(modes.is_active());
        assert!(modes.restore(&mut Vec::new()).is_ok());
        assert!(!modes.is_active());
    }
}
