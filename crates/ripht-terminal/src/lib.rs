#![warn(missing_docs)]

//! Backend-neutral terminal facts, events, and restoration.
//!
//! Terminal state is measured per descriptor. Rendering, prompts, themes,
//! glyphs, and unattended-operation policy belong to the calling product.
//!
//! The crate installs no signal handlers. Callers must route catchable signals
//! through a safe notification mechanism, such as `signal-hook`'s iterator or
//! a self-pipe, and restore terminal state from normal thread context. Terminal
//! restoration locks and performs I/O, so it is not async-signal-safe. Forced
//! termination paths that do not run destructors, including `SIGKILL`,
//! `std::process::abort`, and `std::process::exit`, cannot restore terminal state.

#[cfg(any(windows, test))]
mod alt_code;
mod alt_screen;
mod event;
mod facts;
mod feed;
mod input;
mod output;
mod raw_mode;
mod sys;

pub use alt_screen::AltScreen;
pub use event::{
    TerminalEvent, TerminalKeyCode, TerminalKeyEvent, TerminalKeyEventKind, TerminalKeyEventState,
    TerminalKeyModifiers, TerminalMediaKey, TerminalModifierKey, TerminalMouseButton,
    TerminalMouseEvent, TerminalMouseEventKind, TerminalNamedKey, TerminalSize,
};
pub use facts::{
    AttachedTerminalFacts, ColorCapability, ForegroundStatus, ProcessGroupId, TerminalFacts,
    inspect_terminal, measure_color,
};
pub use feed::{EventReceiver, EventSender, PublishError, ReceiveError, event_feed};
pub use input::{
    KeyboardEnhancementFlags, TerminalInput, TerminalInputConfig, TerminalInputError,
    TerminalInputModes, TerminalInputState, TerminalInputWait, TerminalInputWaker,
    UnsupportedInputMode,
};
#[cfg(unix)]
pub use output::DRAIN_BOUND;
pub use output::TerminalOutput;
pub use raw_mode::{RawMode, TerminalControlError};
