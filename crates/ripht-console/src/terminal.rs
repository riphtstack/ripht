//! One place determines how big a stream is, because the renderer is not the only caller: a scripting
//! surface hands these same facts to PHP, and two measurements would drift the way two color decisions
//! would.
//!
//! Every answer is per stream. An answer piped into a pager alongside commentary still on the terminal
//! is the ordinary case, and one number would be wrong for one of them. Nothing here is cached: a
//! terminal can be resized while a long watch is running, and a width read once at startup is wrong
//! precisely when someone is watching.

use anstyle::Style;
use ripht_terminal::{TerminalFacts, inspect_terminal};

use crate::facts::Facts;
use crate::report::Stream;
use crate::theme::{Brand, Theme};

/// What the renderer was handed: how to paint, and how much room to paint in.
///
/// Both belong to one destination. A width is a property of a stream, not of a process, so the two
/// travel together and are resolved together.
///
/// Use [`Viewport::of`] to measure a real terminal stream, [`Viewport::from_facts`] when facts were
/// already resolved on another thread, or construct a `Viewport` directly for deterministic tests.
///
/// # Examples
///
/// ```rust
/// use ripht_console::terminal::Viewport;
/// use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
///
/// let viewport = Viewport {
///     theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
///     color: false,
///     width: Some(80),
///     height: None,
/// };
///
/// assert!(viewport.fits(80));
/// assert!(!viewport.fits(81));
/// assert_eq!(viewport.with_height(Some(24)).height, Some(24));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Viewport {
    /// The resolved theme (carrying the injected brand).
    pub theme: Theme,
    /// Whether this stream accepts ANSI styling.
    pub color: bool,
    /// `None` when the destination is not a terminal.
    ///
    /// Absent means *unmeasured*, never *narrow*: whatever is reading a file or a pipe is not a person
    /// looking at a fixed number of columns.
    pub width: Option<usize>,
    /// The most lines one render may occupy, or `None` when it is unbounded.
    ///
    /// Set only where a frame is repainted in place: a terminal cannot move its cursor above its top
    /// line, so a frame taller than the screen could never be rewound. A render fitted to this height
    /// windows its long lists and clips the rest.
    pub height: Option<usize>,
}

impl Viewport {
    /// The viewport for one stream, read now, with the caller's injected `brand`.
    ///
    /// `ground_override` names an environment variable the caller honors for an explicit `light`/`dark`
    /// choice (see [`Theme::detect`]); pass `None` to consult only the terminal's own report.
    pub fn of(stream: Stream, brand: Brand, ground_override: Option<&str>) -> Self {
        Self {
            theme: Theme::detect(brand, ground_override),
            color: color_enabled(stream),
            width: width_of(stream),
            height: None,
        }
    }

    /// The viewport for a terminal whose facts were resolved ahead of time — no environment is read.
    ///
    /// `device_width` is the terminal's measured column count; a declared `COLUMNS` in `facts` wins over
    /// it, the same precedence as [`width_of`].
    pub fn from_facts(facts: Facts, brand: Brand, device_width: Option<usize>) -> Self {
        Self {
            theme: Theme::new(facts.depth, facts.glyphs, facts.ground, brand),
            color: facts.color,
            width: facts.columns.or(device_width),
            height: None,
        }
    }

    /// This viewport, bounded to `height` lines per render.
    #[must_use]
    pub fn with_height(self, height: Option<usize>) -> Self {
        Self { height, ..self }
    }

    /// The style as-is when this stream accepts color, or an empty style when it does not.
    pub fn style(self, style: Style) -> Style {
        if self.color { style } else { Style::new() }
    }

    /// Whether `columns` will fit.
    ///
    /// Unmeasured always fits: a pipe or a file has no column count to fit into.
    pub fn fits(self, columns: usize) -> bool {
        self.width.is_none_or(|width| columns <= width)
    }
}

/// How big a stream's device is, in rows and columns, if it is a terminal at all.
///
/// `None` for a pipe or a file: there is nothing to fit into. The selected stream is measured directly,
/// preserving the distinction between an answer pipe and commentary still attached to a terminal.
pub fn size_of(stream: Stream) -> Option<(usize, usize)> {
    let size = terminal_facts(stream).size()?;

    Some((usize::from(size.rows()), usize::from(size.columns())))
}

/// How many columns to lay out a stream for.
///
/// `COLUMNS` wins over the device when it names a usable width — that is the variable's purpose: it makes
/// narrow output demonstrable without a pseudo-terminal. It is consulted only once the stream is known to
/// be a terminal, so an exported `COLUMNS` cannot start measuring a pipe.
pub fn width_of(stream: Stream) -> Option<usize> {
    let facts = terminal_facts(stream);
    if !facts.is_terminal() {
        return None;
    }

    resolved_width(facts, declared_width())
}

fn resolved_width(facts: TerminalFacts, declared: Option<usize>) -> Option<usize> {
    let columns = usize::from(facts.size()?.columns());

    Some(declared.unwrap_or(columns))
}

fn declared_width() -> Option<usize> {
    width_from(std::env::var_os("COLUMNS").as_deref())
}

/// Split from its environment so the parsing is provable without setting a variable other threads read.
pub(crate) fn width_from(declared: Option<&std::ffi::OsStr>) -> Option<usize> {
    declared?
        .to_str()?
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|columns| *columns > 0)
}

/// Whether a stream is a terminal.
///
/// Per stream, and about the device rather than the person: in a run with a piped answer and a terminal
/// for its commentary, the two streams differ.
pub fn is_terminal(stream: Stream) -> bool {
    terminal_facts(stream).is_terminal()
}

fn terminal_facts(stream: Stream) -> TerminalFacts {
    match stream {
        Stream::Answer => inspect_terminal(std::io::stdout(), None, None, false),
        Stream::Commentary => inspect_terminal(std::io::stderr(), None, None, false),
    }
}

/// Whether a person is on the other end to answer a prompt or watch a redraw.
///
/// Both ends of the interaction, not just one: input must be a terminal to type
/// an answer, and commentary must be a terminal to draw it. `CI` set means a job
/// is driving, so nothing waits on an answer that will never come — the check a
/// live region and a prompt share to decide whether to redraw or fall back to a
/// pipe-safe transcript.
pub fn attended() -> bool {
    std::io::IsTerminal::is_terminal(&std::io::stdin())
        && is_terminal(Stream::Commentary)
        && std::env::var_os("CI").is_none()
}

fn color_enabled(stream: Stream) -> bool {
    let choice = match stream {
        Stream::Answer => anstream::AutoStream::choice(&std::io::stdout()),
        Stream::Commentary => anstream::AutoStream::choice(&std::io::stderr()),
    };

    matches!(
        choice,
        anstream::ColorChoice::Always | anstream::ColorChoice::AlwaysAnsi
    )
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use ripht_terminal::{AttachedTerminalFacts, ColorCapability, ForegroundStatus, TerminalSize};

    use super::*;
    use crate::theme::{Depth, Glyphs, Ground};

    fn theme() -> Theme {
        Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default())
    }

    /// The rule the layout rests on: no measurement means no narrowing. Tests and piped output are both
    /// unmeasured.
    #[test]
    fn an_unmeasured_viewport_fits_anything() {
        let viewport = Viewport {
            theme: theme(),
            color: false,
            width: None,
            height: None,
        };

        assert!(viewport.fits(0));
        assert!(viewport.fits(10_000));
    }

    #[test]
    fn a_measured_viewport_fits_up_to_its_width_and_no_further() {
        let viewport = Viewport {
            theme: theme(),
            color: false,
            width: Some(80),
            height: None,
        };

        assert!(viewport.fits(79));
        assert!(viewport.fits(80));
        assert!(!viewport.fits(81));
    }

    #[test]
    fn a_redirected_stream_has_no_width_even_when_one_is_declared() {
        assert_eq!(resolved_width(TerminalFacts::Redirected, None), None);
        assert_eq!(resolved_width(TerminalFacts::Redirected, Some(60)), None);
    }

    #[test]
    fn an_attached_stream_uses_a_declared_width_before_its_device_width() {
        let facts = TerminalFacts::Attached(AttachedTerminalFacts::new(
            Some(TerminalSize::new(24, 80)),
            ColorCapability::None,
            ForegroundStatus::Unsupported,
        ));

        assert_eq!(resolved_width(facts, None), Some(80));
        assert_eq!(resolved_width(facts, Some(60)), Some(60));
    }

    #[test]
    fn a_declared_width_is_read_when_it_names_a_usable_number() {
        assert_eq!(width_from(Some(OsStr::new("60"))), Some(60));
        assert_eq!(width_from(Some(OsStr::new(" 60 "))), Some(60));
    }

    /// Every one of these falls back to the device rather than to a guess: an unusable declaration
    /// provides no information about how wide the terminal is.
    #[test]
    fn an_unusable_declared_width_is_ignored() {
        assert_eq!(width_from(None), None);
        assert_eq!(width_from(Some(OsStr::new(""))), None);
        assert_eq!(width_from(Some(OsStr::new("0"))), None);
        assert_eq!(width_from(Some(OsStr::new("-40"))), None);
        assert_eq!(width_from(Some(OsStr::new("wide"))), None);
    }
}
