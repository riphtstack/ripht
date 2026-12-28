//! Point-in-time terminal inspection for a single descriptor or handle.
//!
//! Call [`inspect_terminal`] on a specific stream (such as stdout or stderr) to
//! find out whether it is attached to a real terminal or redirected to a pipe
//! or file, along with its window dimensions, color depth, and (on Unix)
//! whether your process group currently owns the terminal foreground.
//!
//! Environment values (`TERM`, `COLORTERM`, `NO_COLOR`) are passed in
//! explicitly instead of read from the process environment so callers control
//! when and on which thread environment variables are accessed.

use std::ffi::OsStr;
use std::io::IsTerminal;
use std::num::NonZeroI32;

#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(windows)]
use std::os::windows::io::AsHandle;

#[cfg(unix)]
use rustix::process::{Pid, getpgrp};
#[cfg(unix)]
use rustix::termios::tcgetpgrp;

use crate::TerminalSize;

/// Color depth advertised by the terminal environment.
///
/// Returned by [`resolve_color`] and stored on [`AttachedTerminalFacts`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ColorCapability {
    /// Color is disabled (`NO_COLOR`, `TERM=dumb`, unset `TERM` outside Windows) or the
    /// output is redirected rather than attached to a terminal.
    None,
    /// Standard 16-color ANSI output.
    Ansi16,
    /// Indexed 256-color ANSI output (`TERM` contains `256`).
    Ansi256,
    /// 24-bit RGB output (`COLORTERM` is `truecolor` or `24bit`, or `TERM` contains `direct`).
    TrueColor,
}

/// A positive operating-system process-group identifier (PGID).
///
/// Used in [`ForegroundStatus`] on Unix to identify the current process group
/// and the process group that owns the terminal foreground.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct ProcessGroupId(NonZeroI32);

impl ProcessGroupId {
    /// Creates a process-group identifier from a positive OS value.
    ///
    /// Returns `None` when `value` is zero or negative.
    pub const fn new(value: i32) -> Option<Self> {
        if value <= 0 {
            return None;
        }

        match NonZeroI32::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Returns the raw positive operating-system process-group ID.
    pub const fn get(self) -> i32 {
        self.0.get()
    }
}

/// Whether the current process owns the foreground of an attached terminal.
///
/// Checking foreground status before entering [`RawMode`](crate::RawMode) keeps
/// a background job (such as `my-tool &`) from stealing keyboard input from the
/// user's shell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ForegroundStatus {
    /// The current process group owns the terminal foreground.
    Foreground {
        /// The process group that is both current and in the foreground.
        process_group: ProcessGroupId,
    },
    /// Another process group owns the terminal foreground (this process is in
    /// the background).
    Background {
        /// This process's own process group.
        process_group: ProcessGroupId,
        /// The process group that currently owns the terminal foreground.
        foreground_process_group: ProcessGroupId,
    },
    /// This platform does not have Unix foreground process groups (for example,
    /// Windows consoles).
    Unsupported,
    /// This platform supports foreground queries, but querying this descriptor
    /// failed.
    Unavailable,
}

/// Measurements collected for a descriptor that is attached to a terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AttachedTerminalFacts {
    size: Option<TerminalSize>,
    color: ColorCapability,
    foreground: ForegroundStatus,
}

impl AttachedTerminalFacts {
    /// Creates terminal facts from explicit size, color, and foreground values.
    ///
    /// Useful in tests that need predictable terminal facts without a live TTY.
    pub const fn new(
        size: Option<TerminalSize>,
        color: ColorCapability,
        foreground: ForegroundStatus,
    ) -> Self {
        Self {
            size,
            color,
            foreground,
        }
    }

    /// Returns the terminal's current dimensions in rows and columns, if the
    /// operating system reported them.
    pub const fn size(self) -> Option<TerminalSize> {
        self.size
    }

    /// Returns the resolved color depth for this terminal.
    pub const fn color(self) -> ColorCapability {
        self.color
    }

    /// Returns whether this process currently owns the terminal foreground.
    pub const fn foreground(self) -> ForegroundStatus {
        self.foreground
    }
}

/// Point-in-time terminal facts measured for a single file descriptor or handle.
///
/// Returned by [`inspect_terminal`]. Each stream is measured independently:
/// stdout may be [`Redirected`](Self::Redirected) into a pipe while stderr is
/// still [`Attached`](Self::Attached) to a terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalFacts {
    /// The descriptor or handle is redirected to a pipe, file, or null device.
    Redirected,
    /// The descriptor or handle is attached to an interactive terminal.
    Attached(AttachedTerminalFacts),
}

impl TerminalFacts {
    /// Returns `true` when the measured descriptor or handle is a terminal.
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Attached(_))
    }

    /// Returns the measured terminal dimensions, or `None` if redirected or
    /// unavailable.
    pub const fn size(&self) -> Option<TerminalSize> {
        match self {
            Self::Redirected => None,
            Self::Attached(facts) => facts.size(),
        }
    }

    /// Returns the effective color depth, or [`ColorCapability::None`] when
    /// redirected.
    pub const fn color(&self) -> ColorCapability {
        match self {
            Self::Redirected => ColorCapability::None,
            Self::Attached(facts) => facts.color(),
        }
    }

    /// Returns foreground ownership when attached, or `None` when redirected.
    pub const fn foreground(&self) -> Option<ForegroundStatus> {
        match self {
            Self::Redirected => None,
            Self::Attached(facts) => Some(facts.foreground()),
        }
    }
}

/// Inspects a single Unix file descriptor and reports its current terminal facts.
///
/// Pass `term`, `colorterm`, and `no_color` explicitly so your application
/// decides where and when environment variables are read. A redirected
/// descriptor returns [`TerminalFacts::Redirected`] with no size, no color, and
/// no foreground status.
///
/// # Examples
///
/// ```rust
/// use std::ffi::OsStr;
/// use ripht_terminal::{ColorCapability, inspect_terminal};
///
/// let facts = inspect_terminal(
///     std::io::stdout(),
///     Some(OsStr::new("xterm-256color")),
///     None,
///     false,
/// );
///
/// if facts.is_terminal() {
///     assert_eq!(facts.color(), ColorCapability::Ansi256);
/// } else {
///     assert_eq!(facts.color(), ColorCapability::None);
/// }
/// ```
#[cfg(unix)]
pub fn inspect_terminal<Fd: AsFd>(
    fd: Fd,
    term: Option<&OsStr>,
    colorterm: Option<&OsStr>,
    no_color: bool,
) -> TerminalFacts {
    let fd = fd.as_fd();

    if !fd.is_terminal() {
        return TerminalFacts::Redirected;
    }

    let size = terminal_size::terminal_size_of(fd)
        .map(|(width, height)| TerminalSize::new(height.0, width.0));
    let process_group = ProcessGroupId(getpgrp().as_raw_nonzero());
    let foreground = match tcgetpgrp(fd).ok().map(Pid::as_raw_nonzero) {
        Some(foreground) if foreground == process_group.0 => {
            ForegroundStatus::Foreground { process_group }
        }
        Some(foreground) => ForegroundStatus::Background {
            process_group,
            foreground_process_group: ProcessGroupId(foreground),
        },
        None => ForegroundStatus::Unavailable,
    };

    TerminalFacts::Attached(AttachedTerminalFacts::new(
        size,
        resolve_color(term, colorterm, no_color),
        foreground,
    ))
}

/// Inspects a single Windows handle and reports its current terminal facts.
///
/// Pass `term`, `colorterm`, and `no_color` explicitly so your application
/// decides where and when environment variables are read. A redirected handle
/// returns [`TerminalFacts::Redirected`] with no size or color; attached
/// Windows consoles report [`ForegroundStatus::Unsupported`].
///
/// # Examples
///
/// ```rust
/// use std::ffi::OsStr;
/// use ripht_terminal::{ColorCapability, inspect_terminal};
///
/// let facts = inspect_terminal(
///     std::io::stdout(),
///     Some(OsStr::new("xterm-256color")),
///     None,
///     false,
/// );
///
/// if facts.is_terminal() {
///     assert_eq!(facts.color(), ColorCapability::Ansi256);
/// } else {
///     assert_eq!(facts.color(), ColorCapability::None);
/// }
/// ```
#[cfg(windows)]
pub fn inspect_terminal<Handle: AsHandle>(
    handle: Handle,
    term: Option<&OsStr>,
    colorterm: Option<&OsStr>,
    no_color: bool,
) -> TerminalFacts {
    let handle = handle.as_handle();

    if !handle.is_terminal() {
        return TerminalFacts::Redirected;
    }

    let size = terminal_size::terminal_size_of(handle)
        .map(|(width, height)| TerminalSize::new(height.0, width.0));

    TerminalFacts::Attached(AttachedTerminalFacts::new(
        size,
        resolve_color(term, colorterm, no_color),
        ForegroundStatus::Unsupported,
    ))
}

/// Resolves color depth from `TERM`, `COLORTERM`, and `NO_COLOR`.
///
/// Precedence:
///
/// 1. `no_color == true` or `TERM=dumb` -> [`ColorCapability::None`].
/// 2. `COLORTERM` is `truecolor` or `24bit` (case-insensitive), or `TERM` contains `direct`
///    (case-insensitive) -> [`ColorCapability::TrueColor`].
/// 3. `TERM` contains `256` -> [`ColorCapability::Ansi256`].
/// 4. Any other non-empty `TERM` -> [`ColorCapability::Ansi16`].
/// 5. Unset or empty `TERM` -> [`ColorCapability::None`], or [`ColorCapability::Ansi16`] on Windows,
///    whose consoles set no `TERM`.
///
/// # Examples
///
/// ```rust
/// use std::ffi::OsStr;
/// use ripht_terminal::{ColorCapability, resolve_color};
///
/// assert_eq!(
///     resolve_color(Some(OsStr::new("xterm")), Some(OsStr::new("truecolor")), false),
///     ColorCapability::TrueColor,
/// );
/// assert_eq!(
///     resolve_color(Some(OsStr::new("xterm-256color")), None, false),
///     ColorCapability::Ansi256,
/// );
/// assert_eq!(
///     resolve_color(Some(OsStr::new("xterm-256color")), Some(OsStr::new("truecolor")), true),
///     ColorCapability::None,
/// );
/// ```
pub fn resolve_color(
    term: Option<&OsStr>,
    colorterm: Option<&OsStr>,
    no_color: bool,
) -> ColorCapability {
    if no_color || term == Some(OsStr::new("dumb")) {
        return ColorCapability::None;
    }

    let colorterm = colorterm.and_then(OsStr::to_str).unwrap_or_default();

    if colorterm.eq_ignore_ascii_case("truecolor") || colorterm.eq_ignore_ascii_case("24bit") {
        return ColorCapability::TrueColor;
    }

    let term = term
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();

    if term.contains("direct") {
        ColorCapability::TrueColor
    } else if term.contains("256") {
        ColorCapability::Ansi256
    } else if term.is_empty() && !cfg!(windows) {
        ColorCapability::None
    } else {
        ColorCapability::Ansi16
    }
}
