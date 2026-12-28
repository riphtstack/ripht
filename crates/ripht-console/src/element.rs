//! Content elements (headings, facts, tables, statuses, and interactive prompts) without styling.
//!
//! Callers describe *what* to display—never color, width, or TTY detection—so one value can render
//! as styled terminal text or as JSON, and PHP prompts can send an `Element` tree for Rust to draw.
//!
//! The list of variants is meant to stay deliberate. When something does not fit, it is usually a
//! table; `Child` exists only for subordinate body text under the element that names it.

/// The largest gap a layout renders between adjacent children.
pub const MAX_GAP: usize = 1_000;

/// The deepest tree-node indentation the renderer accepts.
pub const MAX_TREE_DEPTH: usize = 500;

/// The most layout containers that may nest on one render path.
pub const MAX_LAYOUT_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LayoutDepthExceeded;

pub(crate) fn layout_depth_error() -> String {
    format!("render layouts nest deeper than {MAX_LAYOUT_DEPTH}")
}

/// How a heading sits on the page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Level {
    /// The one line naming what ran.
    Title,
    /// A named group inside it.
    Section,
}

/// What a message means, independent of how it is colored.
///
/// The conventional terminal meanings are fixed here so a tool's accent color is never red, yellow,
/// green, or blue: telling an error from a note must not require learning a palette. The engine owns
/// the color for every tone, so no consumer ever names a hex.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tone {
    /// Something finished well.
    Success,
    /// A note that is not a verdict.
    Info,
    /// Something that did not stop the run but should not be ignored.
    Warn,
    /// Something that stopped the run.
    Error,
    /// Incidental, de-emphasized text — rendered in the universal gray.
    Muted,
    /// An interactive prompt marker — the one tone that reads as the brand accent.
    Prompt,
}

/// How far a status tone reaches into the line.
///
/// Most statuses need only a colored marker. Dense diagnostic streams also color the location that
/// identifies each record, leaving its rule code and message quieter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StatusEmphasis {
    /// Color only the leading marker.
    #[default]
    Marker,
    /// Color the subject that identifies the record as well.
    Subject,
}

/// A verdict carried by a short structural separator.
#[derive(Clone, Debug)]
pub struct RuleStatus {
    /// What the following block's verdict is.
    pub tone: Tone,
    /// The thing the verdict is about.
    pub subject: String,
    /// An optional secondary detail.
    pub detail: Option<String>,
}

/// One visible row of a [`Element::Tree`] — the interactive prompt loop flattens the tree (honoring the expanded set)
/// into these; the engine draws the indent and the expand/leaf marker from `depth`/`expandable`/
/// `expanded`.
#[derive(Clone, Debug)]
pub struct TreeNode {
    /// The node's label.
    pub label: String,
    /// Nesting depth from the root (0 = a top-level node), driving the indent.
    pub depth: usize,
    /// Whether the node has children (so it draws an expand marker rather than a leaf marker).
    pub expandable: bool,
    /// Whether an expandable node is currently expanded.
    pub expanded: bool,
}

/// Which way a column's cells line up.
///
/// Numbers read wrong ragged, so a count or a size calls for `End` and everything else takes the
/// default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Align {
    /// Left-aligned (the default).
    #[default]
    Start,
    /// Right-aligned — for counts and sizes.
    End,
}

/// One column of a table: its header and how its cells line up.
#[derive(Clone, Debug)]
pub struct Column {
    /// The column header.
    pub label: String,
    /// How the column's cells line up.
    pub align: Align,
}

impl Column {
    /// A start-aligned column with the given header.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: flattened(label.into()),
            align: Align::Start,
        }
    }

    /// An end-aligned column, for counts and sizes.
    pub fn aligned_end(label: impl Into<String>) -> Self {
        Self {
            label: flattened(label.into()),
            align: Align::End,
        }
    }
}

/// One piece of text, and whether it is primary or incidental.
///
/// `muted` marks incidental detail — a path, a duration, a count — as visual emphasis rather than a
/// second severity level.
///
/// Styled text keeps `text` as the whole string and records where each styled part ends in `spans`,
/// so everything that measures or folds text reads the one string whatever its styling. Plain text has
/// no spans and costs nothing extra.
#[derive(Clone, Debug)]
pub struct Text {
    /// The text itself: for styled text, every part in order.
    pub text: String,
    /// Whether the text is incidental detail. Styled text styles each part by its role instead.
    pub muted: bool,
    /// For styled text, each part's role and the byte offset in `text` where the part ends, in order;
    /// empty for plain text.
    pub spans: Vec<Span>,
}

/// Where one styled part of a [`Text`] ends, and the role its bytes are drawn in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Span {
    /// The byte offset in the text where this part ends; it starts where the previous part ended.
    pub end: usize,
    /// The role this part is drawn in.
    pub role: Role,
}

/// A styled part's role. The theme decides what each role looks like, as it does for [`Tone`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    /// Ordinary body text.
    Plain,
    /// The brand accent.
    Accent,
    /// Incidental detail.
    Muted,
    /// A good outcome.
    Success,
    /// Something worth knowing.
    Info,
    /// Something to look at.
    Warn,
    /// A failure.
    Error,
    /// A prompt's own marking.
    Prompt,
    /// Body text given weight.
    Strong,
}

impl Role {
    /// The role for its wire token, the lowercase variant name.
    pub fn from_token(token: &str) -> Option<Self> {
        Some(match token {
            "plain" => Self::Plain,
            "accent" => Self::Accent,
            "muted" => Self::Muted,
            "success" => Self::Success,
            "info" => Self::Info,
            "warn" => Self::Warn,
            "error" => Self::Error,
            "prompt" => Self::Prompt,
            "strong" => Self::Strong,
            _ => return None,
        })
    }
}

impl Text {
    /// Primary text.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: flattened(text.into()),
            muted: false,
            spans: Vec::new(),
        }
    }

    /// Incidental, de-emphasized text.
    pub fn muted(text: impl Into<String>) -> Self {
        Self {
            text: flattened(text.into()),
            muted: true,
            spans: Vec::new(),
        }
    }

    /// Text made of parts, each drawn in its own role.
    pub fn styled<S: Into<String>>(parts: impl IntoIterator<Item = (S, Role)>) -> Self {
        let mut text = String::new();
        let mut spans = Vec::new();
        for (part, role) in parts {
            text.push_str(&flattened(part.into()));
            spans.push(Span {
                end: text.len(),
                role,
            });
        }

        Self {
            text,
            muted: false,
            spans,
        }
    }

    /// This text with every part safe to print. Each part is flattened on its own, since replacing a
    /// control character can change its byte length and would move every span end after it. Spans
    /// that don't cut `text` into whole parts (out of order, past its end, or mid-character) can only
    /// come from a hand-built value; that text is kept, plain.
    fn flattened(self) -> Self {
        let Some(parts) = self.parts() else {
            return Self {
                text: flattened(self.text),
                muted: self.muted,
                spans: Vec::new(),
            };
        };
        if parts.is_empty() {
            return Self {
                text: flattened(self.text),
                ..self
            };
        }

        let parts: Vec<(String, Role)> = parts
            .into_iter()
            .map(|(part, role)| (part.to_owned(), role))
            .collect();

        Self::styled(parts)
    }

    /// Whether flattening this text would leave it unchanged.
    fn is_flattened(&self) -> bool {
        if self.text.chars().any(char::is_control) {
            return false;
        }

        let mut start = 0;
        for span in &self.spans {
            if self.text.get(start..span.end).is_none() {
                return false;
            }
            start = span.end;
        }

        start == self.text.len() || self.spans.is_empty()
    }

    /// The styled parts, in order, or `None` when the spans don't cut `text` into whole parts.
    pub(crate) fn parts(&self) -> Option<Vec<(&str, Role)>> {
        let mut start = 0;
        let mut parts = Vec::with_capacity(self.spans.len());
        for span in &self.spans {
            parts.push((self.text.get(start..span.end)?, span.role));
            start = span.end;
        }

        (start == self.text.len() || self.spans.is_empty()).then_some(parts)
    }
}

/// Replaces control characters so a string measures and paints as the columns it occupies.
///
/// A cell is measured in display columns to lay out a table. A line break occupies two rows while
/// measuring as one, misaligning every row below it; an escape sequence measures as several columns
/// while painting none, or repaints the line. Both arrive here for real, since diagnostic messages are
/// derived from a developer's own source. The replacements are plain ASCII: this runs before the theme
/// is applied, so it cannot assume the terminal draws anything a plain terminal would not.
pub(crate) fn flattened(text: String) -> String {
    if !text.chars().any(char::is_control) {
        return text;
    }

    text.chars()
        .map(|character| match character {
            // Whitespace that would move the cursor becomes whitespace that does not.
            '\n' | '\r' | '\t' => ' ',
            other if other.is_control() => '?',
            other => other,
        })
        .collect()
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

/// Everything the engine can render.
///
/// Every string here reaches a terminal, so every string passes through `flattened` first (see
/// [`Text`]). The constructors call it, but Rust cannot make an enum's public fields do the same — so
/// the guarantee is applied where the element leaves for output, via `Element::flattened`, not where
/// it is built. A struct literal written later is covered without its author knowing any of this.
///
/// # Examples
///
/// ```rust
/// use ripht_console::element::{Column, Element, Text, Tone};
/// use ripht_console::human;
/// use ripht_console::terminal::Viewport;
/// use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
///
/// let elements = vec![
///     Element::section("Summary"),
///     Element::facts(None, [("php", "8.5.14"), ("mode", "embed")]),
///     Element::Table {
///         columns: vec![Column::new("check"), Column::aligned_end("ms")],
///         rows: vec![vec![Text::new("opcache"), Text::new("2")]],
///         hidden: 0,
///     },
///     Element::message(Tone::Warn, "1 extension outdated").with_hint("ripht ext list"),
/// ];
///
/// let viewport = Viewport {
///     theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
///     color: false,
///     width: Some(60),
///     height: None,
/// };
///
/// let out = human::render(&elements, viewport);
/// assert!(out.contains("Summary"));
/// assert!(out.contains("opcache"));
/// assert!(out.contains("ripht ext list"));
/// ```
#[derive(Clone, Debug)]
pub enum Element {
    /// A heading line.
    Heading {
        /// The heading text.
        text: String,
        /// How the heading sits on the page.
        level: Level,
    },
    /// A block of name-and-value pairs.
    Facts {
        /// An optional block title.
        title: Option<String>,
        /// The name/value rows.
        rows: Vec<(String, Text)>,
    },
    /// A columnar table.
    Table {
        /// The column headers + alignment.
        columns: Vec<Column>,
        /// The cell rows.
        rows: Vec<Vec<Text>>,
        /// Rows left out of this render — counted, not silently dropped, so a truncated table never
        /// reads as complete.
        hidden: usize,
    },
    /// One line about one thing: what it was, how it went, and what it cost.
    Status {
        /// The verdict.
        tone: Tone,
        /// How far the tone reaches into the line.
        emphasis: StatusEmphasis,
        /// The thing the status is about.
        subject: String,
        /// An optional secondary detail.
        detail: Option<String>,
    },
    /// A titled list.
    Listing {
        /// An optional list title.
        title: Option<String>,
        /// The list items.
        items: Vec<Text>,
        /// Items left out of this render.
        hidden: usize,
    },
    /// A subordinate body line under the element that names it.
    Child {
        /// The subordinate text.
        text: Text,
    },
    /// Text from the left edge with no glyph and no indent, folding flush left: a hint bar, a footer.
    Line {
        /// The text.
        text: Text,
    },
    /// A short visual separator, optionally carrying the verdict for the block that follows it.
    Rule {
        /// The optional verdict.
        status: Option<RuleStatus>,
    },
    /// Something addressed to the person running the command, with an optional next step. The hint is
    /// where "here is the command you want" belongs.
    Message {
        /// The verdict.
        tone: Tone,
        /// The message text.
        text: String,
        /// An optional next step (often a command to run).
        hint: Option<String>,
    },
    /// An animated spinner: a message and a monotonic frame counter.
    ///
    /// The first of the interactive-widget variants. A direct render supplies a frame snapshot; a
    /// console session replaces it from the engine's clock. The engine owns the glyph set and renders
    /// `frames[frame % frames.len()]` either way.
    Spinner {
        /// What the spinner is waiting on.
        message: String,
        /// A monotonic frame counter; the engine renders it modulo the frame-set length.
        frame: usize,
    },
    /// A determinate progress bar: a message and a completion ratio.
    ///
    /// The caller supplies only the ratio; the engine owns the bar width, the fill
    /// glyphs and their ASCII fallback, the accent, and the percentage readout.
    Progress {
        /// What is progressing.
        message: String,
        /// Completion in `0.0..=1.0`; the engine clamps and renders the fill + percentage.
        ratio: f64,
    },
    /// A single-line text input: a label and the current value with a cursor.
    ///
    /// The caller supplies the label, the value, and the cursor's character index;
    /// the engine owns the prompt marker, the cursor glyph and its placement, and — when `mask` is
    /// set — the mask glyph substituted for each character (a password field).
    InputField {
        /// The prompt label.
        label: String,
        /// The value entered so far.
        value: String,
        /// The cursor's position as a character index into `value` (`0..=value.chars().count()`).
        cursor: usize,
        /// Whether to mask the value (a password).
        mask: bool,
    },
    /// A yes/no confirmation: a label and the current boolean choice.
    ///
    /// The caller supplies the label and the current value; the engine draws both options with the
    /// selected one accented and the other muted.
    Confirm {
        /// The prompt label.
        label: String,
        /// The current choice (`true` = yes).
        value: bool,
    },
    /// A single-choice list: a label, the (already-filtered) visible items, the active index, and the
    /// current filter text.
    ///
    /// The reducer owns *which* items match the typed filter and the active index into them (that is
    /// interaction state); the engine owns the marker, the highlight, and the layout. `items` is what
    /// to show; `active` indexes into it; `filter` is shown in the header when present.
    ChoiceList {
        /// The prompt label.
        label: String,
        /// The visible items (already narrowed by the prompt loop's filter).
        items: Vec<String>,
        /// The highlighted item, indexed into `items`.
        active: usize,
        /// The current filter text, shown in the header when present.
        filter: Option<String>,
    },
    /// A multi-choice list: like [`Element::ChoiceList`] but each visible item carries a checkbox.
    ///
    /// The reducer owns the visible items, the active index, and which are selected; the engine owns
    /// the checkbox glyphs, the marker, and the highlight.
    MultiChoiceList {
        /// The prompt label.
        label: String,
        /// The visible items (already narrowed by the prompt loop's filter).
        items: Vec<String>,
        /// The highlighted item, indexed into `items`.
        active: usize,
        /// The indices (into `items`) that are checked.
        selected: Vec<usize>,
    },
    /// A number field: a label and the value as entered, with optional bounds shown as a hint.
    ///
    /// The reducer owns the value text and stepping/validation against the bounds; the engine draws
    /// the label, the value, and a muted bounds hint.
    NumberField {
        /// The prompt label.
        label: String,
        /// The current value, as text (the prompt loop parses/steps it).
        value: String,
        /// An optional lower bound, shown in the hint.
        min: Option<f64>,
        /// An optional upper bound, shown in the hint.
        max: Option<f64>,
        /// An optional step, shown in the hint.
        step: Option<f64>,
    },
    /// A path input: a text field plus completion suggestions computed by the caller.
    PathField {
        /// The prompt label.
        label: String,
        /// The value entered so far.
        value: String,
        /// The cursor's character index into `value`.
        cursor: usize,
        /// Completion suggestions to show beneath the field (reducer-computed).
        completions: Vec<String>,
    },
    /// A navigable tree: the visible nodes (flattened by the prompt loop) and the active row.
    ///
    /// The engine owns the indent, the expand/collapse and leaf markers, and the highlight; the
    /// reducer owns which nodes are visible (the expanded set) and the cursor.
    Tree {
        /// The visible nodes, in display order.
        nodes: Vec<TreeNode>,
        /// The highlighted node, indexed into `nodes`.
        cursor: usize,
    },
    /// Children side by side (a row) or stacked (a column), each given a share of the layout's
    /// direction by its [`Size`]. The engine sizes every child to the terminal and draws it inside
    /// its box, so a list in a short box windows and text in a narrow one folds.
    Layout {
        /// Which way the children run.
        direction: Direction,
        /// Columns (a row) or lines (a column) between neighboring children.
        gap: usize,
        /// Each child and its share of the layout's direction.
        children: Vec<(Size, Element)>,
    },
}

/// Which way a [`Element::Layout`]'s children run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// Side by side.
    Row,
    /// Stacked.
    Column,
}

/// How much of a layout's direction one child takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Size {
    /// A share of the room left after the fixed children, in proportion to the other shares.
    Grow(u16),
    /// Exactly this many columns (in a row) or lines (in a column).
    Fixed(u16),
    /// As many columns (in a row) or lines (in a column) as its content takes, giving way when the
    /// layout has less room than that.
    Fit,
}

impl Element {
    /// A title heading.
    pub fn title(text: impl Into<String>) -> Self {
        Self::Heading {
            text: flattened(text.into()),
            level: Level::Title,
        }
    }

    /// A section heading.
    pub fn section(text: impl Into<String>) -> Self {
        Self::Heading {
            text: flattened(text.into()),
            level: Level::Section,
        }
    }

    /// A marker-emphasis status with no detail.
    pub fn status(tone: Tone, subject: impl Into<String>) -> Self {
        Self::Status {
            tone,
            emphasis: StatusEmphasis::Marker,
            subject: flattened(subject.into()),
            detail: None,
        }
    }

    /// A message with no hint.
    pub fn message(tone: Tone, text: impl Into<String>) -> Self {
        Self::Message {
            tone,
            text: flattened(text.into()),
            hint: None,
        }
    }

    /// A subordinate body line.
    pub fn child(text: impl Into<Text>) -> Self {
        Self::Child { text: text.into() }
    }

    /// Text from the left edge, with no glyph and no indent.
    pub fn line(text: impl Into<Text>) -> Self {
        Self::Line { text: text.into() }
    }

    /// A spinner at a given frame — the message and a monotonic frame counter.
    pub fn spinner(message: impl Into<String>, frame: usize) -> Self {
        Self::Spinner {
            message: flattened(message.into()),
            frame,
        }
    }

    /// A progress bar at a given completion ratio.
    pub fn progress(message: impl Into<String>, ratio: f64) -> Self {
        Self::Progress {
            message: flattened(message.into()),
            ratio,
        }
    }

    /// A text input with the cursor at a character index.
    pub fn input(label: impl Into<String>, value: impl Into<String>, cursor: usize) -> Self {
        Self::InputField {
            label: flattened(label.into()),
            value: flattened(value.into()),
            cursor,
            mask: false,
        }
    }

    /// A masked password input with the cursor at a character index.
    pub fn password(label: impl Into<String>, value: impl Into<String>, cursor: usize) -> Self {
        Self::InputField {
            label: flattened(label.into()),
            value: flattened(value.into()),
            cursor,
            mask: true,
        }
    }

    /// A yes/no confirmation at its current choice.
    pub fn confirm(label: impl Into<String>, value: bool) -> Self {
        Self::Confirm {
            label: flattened(label.into()),
            value,
        }
    }

    /// A single-choice list: the visible items, the active index, and an optional filter.
    pub fn choice_list(
        label: impl Into<String>,
        items: impl IntoIterator<Item = String>,
        active: usize,
        filter: Option<String>,
    ) -> Self {
        Self::ChoiceList {
            label: flattened(label.into()),
            items: items.into_iter().map(flattened).collect(),
            active,
            filter: filter.map(flattened),
        }
    }

    /// A plain separator.
    pub fn rule() -> Self {
        Self::Rule { status: None }
    }

    /// A separator carrying a verdict for the block that follows.
    pub fn status_rule(tone: Tone, subject: impl Into<String>) -> Self {
        Self::Rule {
            status: Some(RuleStatus {
                tone,
                subject: flattened(subject.into()),
                detail: None,
            }),
        }
    }

    /// Attaches the one command that resolves a [`Self::Message`].
    ///
    /// Offering the exact line to run beats describing what the reader should go and find out.
    pub fn with_hint(self, hint: impl Into<String>) -> Self {
        match self {
            Self::Message { tone, text, .. } => Self::Message {
                tone,
                text,
                hint: Some(flattened(hint.into())),
            },
            other => other,
        }
    }

    /// Attaches muted metadata to a [`Self::Status`] or status [`Self::Rule`].
    pub fn with_detail(self, detail: impl Into<String>) -> Self {
        match self {
            Self::Status {
                tone,
                emphasis,
                subject,
                ..
            } => Self::Status {
                tone,
                emphasis,
                subject,
                detail: Some(flattened(detail.into())),
            },
            Self::Rule {
                status: Some(status),
            } => Self::Rule {
                status: Some(RuleStatus {
                    tone: status.tone,
                    subject: status.subject,
                    detail: Some(flattened(detail.into())),
                }),
            },
            other => other,
        }
    }

    /// A block of facts, built from pairs.
    pub fn facts<K, V>(title: Option<&str>, rows: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<Text>,
    {
        Self::Facts {
            title: title.map(|title| flattened(title.to_owned())),
            rows: rows
                .into_iter()
                .map(|(key, value)| (flattened(key.into()), value.into()))
                .collect(),
        }
    }

    /// A list, with nothing hidden.
    pub fn listing<I: Into<Text>>(title: Option<&str>, items: impl IntoIterator<Item = I>) -> Self {
        Self::Listing {
            title: title.map(|title| flattened(title.to_owned())),
            items: items.into_iter().map(Into::into).collect(),
            hidden: 0,
        }
    }

    /// The same element with every string it carries safe to print.
    ///
    /// Called when an element crosses the render-intent wire. The render boundary applies it as a
    /// backstop for a direct Rust struct literal. Idempotent and cheap on clean text.
    pub(crate) fn flattened(self) -> Self {
        fn text(value: Text) -> Text {
            value.flattened()
        }

        match self {
            Self::Heading {
                text: heading,
                level,
            } => Self::Heading {
                text: flattened(heading),
                level,
            },
            Self::Facts { title, rows } => Self::Facts {
                title: title.map(flattened),
                rows: rows
                    .into_iter()
                    .map(|(key, value)| (flattened(key), text(value)))
                    .collect(),
            },
            Self::Table {
                columns,
                rows,
                hidden,
            } => Self::Table {
                columns: columns
                    .into_iter()
                    .map(|column| Column {
                        label: flattened(column.label),
                        align: column.align,
                    })
                    .collect(),
                rows: rows
                    .into_iter()
                    .map(|row| row.into_iter().map(text).collect())
                    .collect(),
                hidden,
            },
            Self::Status {
                tone,
                emphasis,
                subject,
                detail,
            } => Self::Status {
                tone,
                emphasis,
                subject: flattened(subject),
                detail: detail.map(flattened),
            },
            Self::Listing {
                title,
                items,
                hidden,
            } => Self::Listing {
                title: title.map(flattened),
                items: items.into_iter().map(text).collect(),
                hidden,
            },
            Self::Child { text: body } => Self::Child { text: text(body) },
            Self::Line { text: body } => Self::Line { text: text(body) },
            Self::Rule { status } => Self::Rule {
                status: status.map(|status| RuleStatus {
                    tone: status.tone,
                    subject: flattened(status.subject),
                    detail: status.detail.map(flattened),
                }),
            },
            Self::Message {
                tone,
                text: body,
                hint,
            } => Self::Message {
                tone,
                text: flattened(body),
                hint: hint.map(flattened),
            },
            Self::Spinner { message, frame } => Self::Spinner {
                message: flattened(message),
                frame,
            },
            Self::Progress { message, ratio } => Self::Progress {
                message: flattened(message),
                ratio,
            },
            Self::InputField {
                label,
                value,
                cursor,
                mask,
            } => Self::InputField {
                label: flattened(label),
                value: flattened(value),
                cursor,
                mask,
            },
            Self::Confirm { label, value } => Self::Confirm {
                label: flattened(label),
                value,
            },
            Self::ChoiceList {
                label,
                items,
                active,
                filter,
            } => Self::ChoiceList {
                label: flattened(label),
                items: items.into_iter().map(flattened).collect(),
                active,
                filter: filter.map(flattened),
            },
            Self::MultiChoiceList {
                label,
                items,
                active,
                selected,
            } => Self::MultiChoiceList {
                label: flattened(label),
                items: items.into_iter().map(flattened).collect(),
                active,
                selected,
            },
            Self::NumberField {
                label,
                value,
                min,
                max,
                step,
            } => Self::NumberField {
                label: flattened(label),
                value: flattened(value),
                min,
                max,
                step,
            },
            Self::PathField {
                label,
                value,
                cursor,
                completions,
            } => Self::PathField {
                label: flattened(label),
                value: flattened(value),
                cursor,
                completions: completions.into_iter().map(flattened).collect(),
            },
            Self::Layout {
                direction,
                gap,
                children,
            } => Self::Layout {
                direction,
                gap,
                children: children
                    .into_iter()
                    .map(|(size, child)| (size, child.flattened()))
                    .collect(),
            },
            Self::Tree { nodes, cursor } => Self::Tree {
                nodes: nodes
                    .into_iter()
                    .map(|node| TreeNode {
                        label: flattened(node.label),
                        depth: node.depth,
                        expandable: node.expandable,
                        expanded: node.expanded,
                    })
                    .collect(),
                cursor,
            },
        }
    }

    /// Whether render-boundary normalization would allocate a replacement, refusing a layout path
    /// deeper than [`MAX_LAYOUT_DEPTH`] before recursive rendering begins.
    pub(crate) fn needs_flattening(
        &self,
        layout_depth: usize,
    ) -> Result<bool, LayoutDepthExceeded> {
        let clean = |value: &str| !value.chars().any(char::is_control);
        let clean_text = |value: &Text| value.is_flattened();

        Ok(match self {
            Self::Heading { text, .. } => !clean(text),
            Self::Facts { title, rows } => {
                !title.as_deref().is_none_or(clean)
                    || rows
                        .iter()
                        .any(|(key, value)| !clean(key) || !clean_text(value))
            }
            Self::Table { columns, rows, .. } => {
                columns.iter().any(|column| !clean(&column.label))
                    || rows.iter().flatten().any(|value| !clean_text(value))
            }
            Self::Status {
                subject, detail, ..
            } => !clean(subject) || !detail.as_deref().is_none_or(clean),
            Self::Listing { title, items, .. } => {
                !title.as_deref().is_none_or(clean) || items.iter().any(|value| !clean_text(value))
            }
            Self::Child { text } | Self::Line { text } => !clean_text(text),
            Self::Rule { status } => !status.as_ref().is_none_or(|status| {
                clean(&status.subject) && status.detail.as_deref().is_none_or(clean)
            }),
            Self::Message { text, hint, .. } => !clean(text) || !hint.as_deref().is_none_or(clean),
            Self::Spinner { message, .. } | Self::Progress { message, .. } => !clean(message),
            Self::InputField { label, value, .. } | Self::NumberField { label, value, .. } => {
                !clean(label) || !clean(value)
            }
            Self::Confirm { label, .. } => !clean(label),
            Self::ChoiceList {
                label,
                items,
                filter,
                ..
            } => {
                !clean(label)
                    || items.iter().any(|item| !clean(item))
                    || !filter.as_deref().is_none_or(clean)
            }
            Self::MultiChoiceList { label, items, .. } => {
                !clean(label) || items.iter().any(|item| !clean(item))
            }
            Self::PathField {
                label,
                value,
                completions,
                ..
            } => {
                !clean(label)
                    || !clean(value)
                    || completions.iter().any(|completion| !clean(completion))
            }
            Self::Layout { children, .. } => {
                if layout_depth >= MAX_LAYOUT_DEPTH {
                    return Err(LayoutDepthExceeded);
                }

                let mut needs_flattening = false;
                for (_, child) in children {
                    needs_flattening |= child.needs_flattening(layout_depth + 1)?;
                }

                needs_flattening
            }
            Self::Tree { nodes, .. } => nodes.iter().any(|node| !clean(&node.label)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Control characters that would move the cursor or repaint the line are neutralized before the
    /// theme is applied — the guarantee every element relies on to measure as the columns it occupies.
    #[test]
    fn flattening_neutralizes_control_characters() {
        assert_eq!(flattened("a\nb\tc".to_owned()), "a b c");
        assert_eq!(flattened("x\u{1b}[31my".to_owned()), "x?[31my");
        // Clean text is returned untouched (the cheap path).
        assert_eq!(flattened("plain".to_owned()), "plain");
    }

    /// Constructors flatten on the way in; a field-by-field literal is caught by `Element::flattened`
    /// on the way out.
    #[test]
    fn constructors_flatten_their_text() {
        let Element::Message { text, .. } = Element::message(Tone::Error, "one\ntwo") else {
            panic!("expected a message");
        };
        assert_eq!(text, "one two");
    }

    #[test]
    fn flattening_reaches_the_text_of_an_element_built_field_by_field() {
        let broken = "a\nb";
        let elements = [
            Element::Heading {
                text: broken.to_owned(),
                level: Level::Section,
            },
            Element::Facts {
                title: Some(broken.to_owned()),
                rows: vec![(broken.to_owned(), Text::new("c"))],
            },
            Element::Listing {
                title: Some(broken.to_owned()),
                items: vec![Text::new("c")],
                hidden: 0,
            },
            Element::Status {
                tone: Tone::Warn,
                emphasis: StatusEmphasis::Marker,
                subject: broken.to_owned(),
                detail: Some(broken.to_owned()),
            },
            Element::Rule {
                status: Some(RuleStatus {
                    tone: Tone::Error,
                    subject: broken.to_owned(),
                    detail: Some(broken.to_owned()),
                }),
            },
            Element::Message {
                tone: Tone::Error,
                text: broken.to_owned(),
                hint: Some(broken.to_owned()),
            },
            Element::Table {
                columns: vec![Column {
                    label: broken.to_owned(),
                    align: Align::Start,
                }],
                rows: vec![vec![Text::new("c")]],
                hidden: 0,
            },
            Element::Child {
                text: Text {
                    text: broken.to_owned(),
                    muted: false,
                    spans: Vec::new(),
                },
            },
        ];

        for element in elements {
            let flattened = format!("{:?}", element.flattened());

            assert!(!flattened.contains("\\n"), "{flattened}");
            assert!(flattened.contains("a b"), "{flattened}");
        }
    }

    /// `with_hint` attaches the next step to a message.
    #[test]
    fn with_hint_attaches_the_next_step() {
        let Element::Message { hint, .. } =
            Element::message(Tone::Warn, "stale").with_hint("run sync")
        else {
            panic!("expected a message");
        };
        assert_eq!(hint.as_deref(), Some("run sync"));
    }

    /// `with_detail` attaches muted metadata to a status or a status rule.
    #[test]
    fn with_detail_attaches_metadata_to_status_and_rule() {
        let Element::Status { detail, .. } =
            Element::status(Tone::Success, "ready").with_detail("php 8.5")
        else {
            panic!("expected a status");
        };
        assert_eq!(detail.as_deref(), Some("php 8.5"));

        let Element::Rule {
            status: Some(status),
        } = Element::status_rule(Tone::Success, "checks").with_detail("3 passed")
        else {
            panic!("expected a status rule");
        };
        assert_eq!(status.detail.as_deref(), Some("3 passed"));
    }
}
