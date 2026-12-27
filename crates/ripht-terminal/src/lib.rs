#![warn(missing_docs)]

//! Low-level terminal detection, input events, and automatic state restoration.
//!
//! `ripht-terminal` gives you direct, cross-platform control over an attached
//! terminal:
//!
//! - **Inspect a stream** with [`inspect_terminal`] and [`measure_color`] to
//!   check whether a descriptor is a real terminal or redirected to a pipe/file,
//!   how many rows and columns it has, how much color it advertises, and (on
//!   Unix) whether your process is in the foreground.
//! - **Switch terminal modes safely** with [`RawMode`] and [`AltScreen`],
//!   which restore the terminal automatically when dropped — including during
//!   early returns and panics.
//! - **Read normalized input** with [`TerminalInput`] and [`TerminalEvent`] so
//!   keyboard, mouse, paste, focus, and resize events share one type across
//!   Unix and Windows, with an external [`TerminalInputWaker`] to unblock waits
//!   without polling.
//! - **Write reliably to stdout** with [`TerminalOutput`], which finishes full
//!   control sequences even if another part of the process put file descriptor
//!   1 into non-blocking mode.
//!
//! # When to use `ripht-terminal` vs `ripht-console`
//!
//! - Use **`ripht-terminal`** when you are building a custom terminal loop or
//!   only need raw terminal capabilities: TTY checks, window size, raw mode,
//!   alternate screen, or raw key/mouse/resize events.
//! - Use **`ripht-console`** when you want styled CLI output, themes, tables,
//!   progress bars, interactive prompts, `--json` output, or live-updating
//!   status cards. `ripht-console` sits on top of `ripht-terminal` and handles
//!   layout, color fallback, and pipe-safe output for you.
//!
//! # Quick start
//!
//! ```rust
//! use std::ffi::OsStr;
//! use ripht_terminal::{ColorCapability, measure_color};
//!
//! let depth = measure_color(
//!     Some(OsStr::new("xterm-256color")),
//!     Some(OsStr::new("truecolor")),
//!     false,
//! );
//! assert_eq!(depth, ColorCapability::TrueColor);
//! ```
//!
//! # Signals and terminal restoration
//!
//! This crate does not install operating-system signal handlers. If your
//! program catches signals such as `SIGINT`, `SIGTERM`, or `SIGTSTP`, forward
//! the notification to a normal thread (for example using `signal-hook` or a
//! self-pipe) and restore [`RawMode`], [`AltScreen`], or [`TerminalInput`]
//! there. Restoring terminal state acquires locks and performs I/O, so it must
//! never run directly inside an OS signal handler.
//!
//! Exits that skip Rust destructors — `SIGKILL`, [`std::process::abort`], and
//! [`std::process::exit`] — cannot restore the terminal. Let guards drop
//! normally before exiting.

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
