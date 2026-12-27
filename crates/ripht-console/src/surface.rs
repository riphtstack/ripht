//! Output surfaces for writing rendered answers to stdout and commentary to stderr.
//!
//! [`Data`](crate::surface::Data) writes the command's answer and
//! [`Notes`](crate::surface::Notes) writes progress or warnings. A command that
//! hands stdout and stderr directly to a child process receives neither.
//!
//! **Color is fixed per stream, decided once.** `anstream` already handles
//! `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, `TERM=dumb`, redirection and
//! Windows consoles, and strips styling when the destination will not take it.
//! The pure renderer receives the same stream-aware decision through its
//! viewport, and `anstream` remains the final output guard.
//!
//! The brand is injected once, into [`Surfaces`](crate::surface::Surfaces), and
//! carried into every per-stream [`Viewport`](crate::terminal::Viewport) the
//! flush builds — this crate never holds a product identity of its own.

use std::io::Write;

use crate::Project;
use crate::element::Element;
use crate::report::{Detail, Mode, Report, Stream};
use crate::terminal::Viewport;
use crate::theme::Brand;

/// What a command is permitted to write to, given how it reports.
///
/// A command that renders output owns both streams; a command that hands stdout
/// and stderr directly to a child process owns neither. Deriving this from the
/// command definition keeps the two from disagreeing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputMode {
    /// Human output only.
    Human,
    /// Human output, or a JSON document when `--json` is asked for.
    HumanOrJson,
    /// The command hands both descriptors to a child process.
    Passthrough,
}

/// The answer. Survives a pipe.
pub struct Data(anstream::Stdout);

/// Everything reported about producing the answer.
pub struct Notes(anstream::Stderr);

impl Data {
    fn open() -> Self {
        Self(anstream::stdout())
    }

    /// Writes text to the answer stream and flushes it.
    pub fn write(&mut self, text: &str) -> std::io::Result<()> {
        self.0.write_all(text.as_bytes())?;

        self.0.flush()
    }
}

impl Notes {
    fn open() -> Self {
        Self(anstream::stderr())
    }

    /// One line, for a caller that does not hold a [`Notes`].
    ///
    /// A caller with a single line to say — a supervision loop, a warning after
    /// the work is done — should not thread a `Notes` through every frame to
    /// reach it. The text is written as given, so it is already rendered.
    pub fn plain(text: &str) -> std::io::Result<()> {
        Self::open().write(text)
    }

    /// Writes text to the commentary stream and flushes it.
    pub fn write(&mut self, text: &str) -> std::io::Result<()> {
        self.0.write_all(text.as_bytes())?;

        // Flushed per write rather than buffered. A runtime's own diagnostics
        // reach file descriptor 2 without passing through here, so anything held
        // back would surface after output that was produced later.
        self.0.flush()
    }
}

/// The streams a command writes to, plus the injected brand they render with.
///
/// The brand and the optional ground-override environment variable are handed in
/// once; every per-stream [`Viewport`] the flush builds carries them, so the
/// answer and the commentary render with the same identity and the same
/// stream-aware color decision.
pub struct Surfaces {
    sink: Sink,
    brand: Brand,
    ground_override: Option<&'static str>,
}

/// Which descriptors a command holds.
enum Sink {
    Both(Data, Notes),
    /// The command hands both descriptors to a child; the child owns them.
    None,
}

impl Surfaces {
    /// Opens the streams a command in `mode` may write to, rendering with
    /// `brand`.
    ///
    /// `ground_override` names an environment variable honored for an explicit
    /// `light`/`dark` choice (see [`crate::theme::Theme::detect`]); pass `None`
    /// to consult only the terminal's own report.
    pub fn of(mode: OutputMode, brand: Brand, ground_override: Option<&'static str>) -> Self {
        let sink = match mode {
            OutputMode::Human | OutputMode::HumanOrJson => Sink::Both(Data::open(), Notes::open()),
            OutputMode::Passthrough => Sink::None,
        };

        Self {
            sink,
            brand,
            ground_override,
        }
    }

    /// The answer stream, when this command holds one.
    pub fn data(&mut self) -> Option<&mut Data> {
        match &mut self.sink {
            Sink::Both(data, _) => Some(data),
            Sink::None => None,
        }
    }

    /// Writes already-rendered text to one stream, or nothing when the command
    /// holds no descriptors.
    pub fn write(&mut self, stream: Stream, text: &str) -> std::io::Result<()> {
        match (stream, &mut self.sink) {
            (Stream::Answer, Sink::Both(data, _)) => data.write(text),
            (Stream::Commentary, Sink::Both(_, notes)) => notes.write(text),
            (_, Sink::None) => Ok(()),
        }
    }

    /// The viewport for one stream, read now, with the injected brand.
    fn viewport(&self, stream: Stream) -> Viewport {
        Viewport::of(stream, self.brand, self.ground_override)
    }
}

/// Writes one command's answer, in the format its [`Mode`] specifies.
///
/// JSON goes entirely to stdout: a machine consumer needs one document, not a
/// document plus commentary. A human render splits between the two streams, so
/// the answer still survives a pipe that drops the commentary.
///
/// # Errors
///
/// Returns any I/O error from writing or flushing the underlying stream.
///
/// # Examples
///
/// ```rust,no_run
/// use ripht_console::Project;
/// use ripht_console::element::{Element, Tone};
/// use ripht_console::report::{Detail, Mode, Report};
/// use ripht_console::schema::Schema;
/// use ripht_console::surface::{OutputMode, Surfaces, emit};
/// use ripht_console::theme::Brand;
///
/// struct Ready;
///
/// impl Project for Ready {
///     fn schema(&self) -> Schema { Schema::new("mytool.ready", 1) }
///     fn human(&self, _detail: Detail) -> Report {
///         Report::new().succeeding("ready")
///     }
///     fn json(&self) -> serde_json::Value {
///         serde_json::json!({ "ready": true })
///     }
/// }
///
/// let mut surfaces = Surfaces::of(OutputMode::HumanOrJson, Brand::default(), Some("MYTOOL_THEME"));
/// emit(&Ready, Mode::Human, Detail::Default, &mut surfaces)?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn emit(
    report: &dyn Project,
    mode: Mode,
    detail: Detail,
    surfaces: &mut Surfaces,
) -> std::io::Result<()> {
    match mode {
        Mode::Json => {
            let Some(data) = surfaces.data() else {
                return Ok(());
            };
            let document = crate::json::document(report);
            // Indented: `--json` is read by people at least as often as by tools,
            // and a tool does not mind the whitespace.
            let rendered =
                serde_json::to_string_pretty(&document).unwrap_or_else(|_| document.to_string());

            data.write(&format!("{rendered}\n"))
        }
        Mode::Human => {
            let rendered = report.human(detail);

            emit_human(&rendered, surfaces)
        }
    }
}

/// Writes a report in the order the command produced it.
///
/// Consecutive elements bound for the same stream are rendered together, so a
/// heading, its table and the verdict beneath arrive in the order they were
/// written rather than as two blocks that read out of sequence.
pub fn emit_human(report: &Report, surfaces: &mut Surfaces) -> std::io::Result<()> {
    let mut run: Vec<Element> = Vec::new();
    let mut current: Option<Stream> = None;

    for (stream, element) in report.entries() {
        if current != Some(*stream)
            && let Some(stream) = current
        {
            flush(&mut run, stream, surfaces)?;
        }

        current = Some(*stream);
        run.push(element.clone());
    }

    match current {
        Some(stream) => flush(&mut run, stream, surfaces),
        None => Ok(()),
    }
}

fn flush(run: &mut Vec<Element>, stream: Stream, surfaces: &mut Surfaces) -> std::io::Result<()> {
    if run.is_empty() {
        return Ok(());
    }

    if matches!(surfaces.sink, Sink::None) {
        run.clear();

        return Ok(());
    }
    // Measured only now, and only for the one stream this run lands on. A
    // passthrough surface never measures at all.
    let rendered = crate::human::render(run, surfaces.viewport(stream));

    run.clear();

    surfaces.write(stream, &rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A passthrough command hands both descriptors to a child. Writing either
    /// one would interleave with the child's own output.
    #[test]
    fn a_passthrough_leaf_gets_no_streams_at_all() {
        let mut surfaces = Surfaces::of(OutputMode::Passthrough, Brand::default(), None);

        assert!(surfaces.data().is_none());
        assert!(matches!(surfaces.sink, Sink::None));
    }

    #[test]
    fn a_rendering_leaf_gets_both() {
        let mut surfaces = Surfaces::of(OutputMode::HumanOrJson, Brand::default(), None);

        assert!(surfaces.data().is_some());
        assert!(matches!(surfaces.sink, Sink::Both(_, _)));
    }
}
