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
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ColorCapability {
    /// Color is disabled or the destination is not a terminal.
    None,
    /// ANSI 16-color output.
    Ansi16,
    /// ANSI 256-color output.
    Ansi256,
    /// 24-bit color output.
    TrueColor,
}

/// A positive process-group identifier.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct ProcessGroupId(NonZeroI32);

impl ProcessGroupId {
    /// Creates an identifier from a positive operating-system value.
    pub const fn new(value: i32) -> Option<Self> {
        if value <= 0 {
            return None;
        }

        match NonZeroI32::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Returns the operating-system value.
    pub const fn get(self) -> i32 {
        self.0.get()
    }
}

/// Foreground ownership measured for an attached terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ForegroundStatus {
    /// The current process group owns the terminal foreground.
    Foreground {
        /// Current and foreground process group.
        process_group: ProcessGroupId,
    },
    /// Another process group owns the terminal foreground.
    Background {
        /// Current process group.
        process_group: ProcessGroupId,
        /// Process group that owns the terminal foreground.
        foreground_process_group: ProcessGroupId,
    },
    /// The platform does not expose this measurement.
    Unsupported,
    /// The platform supports the measurement, but this query failed.
    Unavailable,
}

/// Facts available for one attached terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AttachedTerminalFacts {
    size: Option<TerminalSize>,
    color: ColorCapability,
    foreground: ForegroundStatus,
}

impl AttachedTerminalFacts {
    /// Creates facts for an attached terminal.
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

    /// Returns the measured terminal dimensions.
    pub const fn size(self) -> Option<TerminalSize> {
        self.size
    }

    /// Returns the effective color depth.
    pub const fn color(self) -> ColorCapability {
        self.color
    }

    /// Returns foreground process-group state.
    pub const fn foreground(self) -> ForegroundStatus {
        self.foreground
    }
}

/// Facts measured for one descriptor at one point in time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalFacts {
    /// The descriptor or handle is redirected.
    Redirected,
    /// The descriptor or handle is attached to a terminal.
    Attached(AttachedTerminalFacts),
}

impl TerminalFacts {
    /// Returns whether the measured descriptor or handle is a terminal.
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Attached(_))
    }

    /// Returns the measured terminal dimensions.
    pub const fn size(&self) -> Option<TerminalSize> {
        match self {
            Self::Redirected => None,
            Self::Attached(facts) => facts.size(),
        }
    }

    /// Returns the effective color depth.
    pub const fn color(&self) -> ColorCapability {
        match self {
            Self::Redirected => ColorCapability::None,
            Self::Attached(facts) => facts.color(),
        }
    }

    /// Returns foreground state when the descriptor is attached.
    pub const fn foreground(&self) -> Option<ForegroundStatus> {
        match self {
            Self::Redirected => None,
            Self::Attached(facts) => Some(facts.foreground()),
        }
    }
}

/// Measures terminal state for one Unix descriptor.
///
/// `term`, `colorterm`, and `no_color` are explicit so callers decide where
/// environment policy is read. A redirected descriptor reports no size,
/// color, or foreground ownership.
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
        measure_color(term, colorterm, no_color),
        foreground,
    ))
}

/// Measures terminal state for one Windows handle.
///
/// `term`, `colorterm`, and `no_color` are explicit so callers decide where
/// environment policy is read. A redirected handle reports no size or color.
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
        measure_color(term, colorterm, no_color),
        ForegroundStatus::Unsupported,
    ))
}

/// Resolves color depth from terminal environment values.
pub fn measure_color(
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

    let term_is_nonempty = term.is_some_and(|value| !value.is_empty());
    let term = term.and_then(OsStr::to_str).unwrap_or_default();

    if term.contains("256color") {
        ColorCapability::Ansi256
    } else if term_is_nonempty {
        ColorCapability::Ansi16
    } else {
        ColorCapability::None
    }
}
