//! Command reports that keep machine-readable answers separate from progress and warnings.
//!
//! Call `with` for the answer a pipe receives and `noting` for progress lines, warnings, and
//! status notes. That split keeps `a-tool check | grep` clean while `a-tool check` still prints
//! commentary in order.

use crate::element::{Element, Tone};

/// How much a human render is allowed to say.
///
/// Passed in rather than stored, and required rather than defaulted, so internal bookkeeping stays off
/// the default output. Every place a caller could mention a probe path, a temp file, a fingerprint or a
/// worker count is a visible `Verbose` branch; a caller with no such branch mentions none of them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Detail {
    /// What happened.
    #[default]
    Default,
    /// What happened, and how the tool went about it.
    Verbose,
}

impl Detail {
    /// Derived from the root verbosity flag.
    pub fn of(verbose: bool) -> Self {
        if verbose {
            Self::Verbose
        } else {
            Self::Default
        }
    }

    /// Whether verbose detail is allowed.
    pub fn is_verbose(self) -> bool {
        self == Self::Verbose
    }
}

/// Human-readable, or machine-readable.
///
/// One switch for the whole binary. Human is the default everywhere; JSON is asked for explicitly, and
/// carries its schema so a consumer can pin it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Mode {
    /// Styled text for a person.
    #[default]
    Human,
    /// A schema-stamped machine document.
    Json,
}

impl Mode {
    /// Derived from a command's own `--json`.
    ///
    /// Per-command rather than a root flag: `--json` means nothing on a passthrough leaf, and a command
    /// definition already records which leaves have one.
    pub fn of(json: bool) -> Self {
        if json { Self::Json } else { Self::Human }
    }
}

/// Which stream an element belongs on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stream {
    /// The answer. Goes to stdout, survives a pipe.
    Answer,
    /// Everything reported about producing it. Goes to stderr.
    Commentary,
}

/// Everything a caller outputs, in the order it was produced.
///
/// One ordered list rather than a list per stream. A caller routinely opens with commentary and closes
/// with more of it: a heading, then the answer, then the verdict. Two lists cannot express that order,
/// since whichever is written first ends up on the wrong side of what it describes.
///
/// A caller never names a stream directly. [`Report::with`] adds the answer (stdout) and
/// [`Report::noting`] adds commentary (stderr), so the call site itself determines which stream an
/// element belongs to.
///
/// # Examples
///
/// ```rust
/// use ripht_console::element::{Element, facts};
/// use ripht_console::report::{Report, Stream};
///
/// let report = Report::new()
///     .noting(Element::section("Runtime"))
///     .with(facts(None, [("php", "8.5")]))
///     .succeeding("ready");
///
/// let streams: Vec<Stream> = report.entries().iter().map(|(stream, _)| *stream).collect();
/// assert_eq!(streams, vec![Stream::Commentary, Stream::Answer, Stream::Commentary]);
/// ```
#[derive(Clone, Debug, Default)]
pub struct Report {
    entries: Vec<(Stream, Element)>,
}

impl Report {
    /// An empty report.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an answer element (stdout stream).
    #[must_use]
    pub fn with(mut self, element: Element) -> Self {
        self.entries.push((Stream::Answer, element.flattened()));

        self
    }

    /// Adds a commentary element (stderr stream).
    #[must_use]
    pub fn noting(mut self, element: Element) -> Self {
        self.entries.push((Stream::Commentary, element.flattened()));

        self
    }

    /// The elements in the order they were added, each with its stream.
    pub fn entries(&self) -> &[(Stream, Element)] {
        &self.entries
    }

    /// A success that states it explicitly.
    ///
    /// "Nothing to report" is the outcome a caller reaches most often, and silence is the wrong way to
    /// convey it: a reader cannot tell a clean run from a run that never started.
    #[must_use]
    pub fn succeeding(self, subject: impl Into<String>) -> Self {
        self.noting(Element::status(Tone::Success, subject))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::element::{Align, Column, Level, RuleStatus, StatusEmphasis, Text};

    /// Verbosity is derived in one place, so a caller never re-derives what the flag meant.
    #[test]
    fn detail_comes_from_the_flag() {
        assert!(Detail::of(true).is_verbose());
        assert!(!Detail::of(false).is_verbose());
    }

    #[test]
    fn a_report_starts_with_nothing_on_either_stream() {
        assert!(Report::new().entries().is_empty());
    }

    /// The entries are one list so their order is preserved. A caller that opens with a heading and
    /// closes with a verdict must render in that order, not as two blocks with one on the wrong side.
    #[test]
    fn entries_keep_the_order_the_caller_said_them_in() {
        let report = Report::new()
            .noting(Element::section("heading"))
            .with(Element::status(Tone::Info, "answer"))
            .noting(Element::message(Tone::Success, "verdict"));
        let streams: Vec<Stream> = report.entries().iter().map(|(stream, _)| *stream).collect();

        assert_eq!(
            streams,
            vec![Stream::Commentary, Stream::Answer, Stream::Commentary],
        );
    }

    /// The two fields exist for this split; a helper that put a success note on the answer stream would
    /// defeat it silently.
    #[test]
    fn a_success_note_stays_off_the_answer_stream() {
        let report = Report::new().succeeding("done");

        assert_eq!(report.entries().len(), 1);
        assert_eq!(report.entries()[0].0, Stream::Commentary);
    }

    /// An element built field by field never calls a constructor, so the flattening guarantee is
    /// applied where it enters the report instead — a raw newline in an analyzer's stderr would
    /// otherwise measure as nothing and undo the renderer's fold.
    #[test]
    fn an_element_built_field_by_field_is_still_flattened() {
        let report = Report::new().noting(Element::Status {
            tone: Tone::Warn,
            emphasis: StatusEmphasis::Marker,
            subject: "phpstan.setup: PHP Fatal error\n  thrown in Foo.php\ton line 3".to_owned(),
            detail: Some("exited with\r\n1".to_owned()),
        });
        let Some((
            _stream,
            Element::Status {
                subject, detail, ..
            },
        )) = report.entries().first()
        else {
            panic!("expected one status");
        };

        assert_eq!(
            subject,
            "phpstan.setup: PHP Fatal error   thrown in Foo.php on line 3",
        );
        assert_eq!(detail.as_deref(), Some("exited with  1"));
    }

    /// Every variant, since the flattening door has to cover all of them.
    #[test]
    fn the_door_covers_every_variant() {
        let broken = "a\nb";
        let report = Report::new()
            .noting(Element::Heading {
                text: broken.to_owned(),
                level: Level::Section,
            })
            .noting(Element::Facts {
                title: Some(broken.to_owned()),
                rows: vec![(broken.to_owned(), Text::new("c"))],
            })
            .noting(Element::Listing {
                title: Some(broken.to_owned()),
                items: vec![Text::new("c")],
                hidden: 0,
            })
            .noting(Element::Child {
                text: Text::new(broken),
            })
            .noting(Element::Rule {
                status: Some(RuleStatus {
                    tone: Tone::Error,
                    subject: broken.to_owned(),
                    detail: Some(broken.to_owned()),
                }),
            })
            .noting(Element::Message {
                tone: Tone::Error,
                text: broken.to_owned(),
                hint: Some(broken.to_owned()),
            })
            .noting(Element::Table {
                columns: vec![Column {
                    label: broken.to_owned(),
                    align: Align::Start,
                }],
                rows: vec![vec![Text::new("c")]],
                hidden: 0,
            });

        for (_stream, element) in report.entries() {
            let rendered = format!("{element:?}");

            assert!(!rendered.contains("\\n"), "{element:?}");
        }
    }
}
