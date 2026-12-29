//! Rendering for the interactive-widget elements.
//!
//! These are the prompt widgets — spinners, input fields, choice lists, progress bars, trees. The
//! caller supplies only state (a message, a frame counter, a cursor position, an active index), and
//! this module decides everything visual: the glyph sets, their ASCII fallbacks, cursor placement,
//! animation frames, bar fills, highlighting, width. Every function here is pure `state -> String` (via
//! [`Viewport`]), so each widget is golden-testable without a terminal, exactly like the report
//! renderer.

use std::fmt::Write;

use crate::element::MAX_TREE_DEPTH;
use crate::layout;
use crate::terminal::Viewport;
use crate::theme::Glyphs;

/// Columns held back on the left, matching the report renderer's gutter.
const GUTTER: &str = "  ";

/// The width of a progress bar's track, in cells, where the line has room for it.
const BAR_WIDTH: usize = 24;

/// The narrowest track before the message is cut: one cell for what is done, one for what is left.
const MIN_BAR_WIDTH: usize = 2;

/// The progress-bar fill and track glyphs — a solid block over a light shade, ASCII `#` over `-`.
const BAR_FILLED: (&str, &str) = ("\u{2588}", "#");
const BAR_TRACK: (&str, &str) = ("\u{2591}", "-");

/// The braille spinner cycle. Ten frames read as smooth rotation on a Unicode terminal.
const SPINNER_UNICODE: [&str; 10] = [
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];

/// The ASCII spinner cycle for a terminal that cannot draw braille — the classic four-step baton.
const SPINNER_ASCII: [&str; 4] = ["-", "\\", "|", "/"];

/// A spinner: the accent-styled current frame glyph, then the message.
///
/// A direct render supplies a frame snapshot; a console session replaces it from the engine's clock.
/// The engine picks the glyph set for the resolved [`Glyphs`] and renders
/// `frames[frame % frames.len()]`. The two sets have different lengths, so each cycles at its own
/// rate. The message is body text and is never repainted.
pub(crate) fn render_spinner(out: &mut String, message: &str, frame: usize, viewport: Viewport) {
    let frames: &[&str] = match viewport.theme.glyphs {
        Glyphs::Unicode => &SPINNER_UNICODE,
        Glyphs::Ascii => &SPINNER_ASCII,
    };
    let glyph = frames[frame % frames.len()];
    let accent = viewport.style(viewport.theme.accent());

    let _ = writeln!(out, "{GUTTER}{accent}{glyph}{accent:#}  {message}");
}

/// A determinate progress bar: `message [████░░░░]   42%`.
///
/// The caller gives only a ratio; the engine clamps it to `0..=1`, sizes the track to the columns the
/// message leaves (from [`MIN_BAR_WIDTH`] to [`BAR_WIDTH`]), picks the fill/track glyphs for the
/// resolved [`Glyphs`], accents the filled run, and appends the rounded percentage, right-aligned so
/// that the line is as wide at `5%` as at `100%`. A message that leaves less than the narrowest track
/// is cut. The fill is rounded so a non-zero ratio always shows at least one cell and a ratio below
/// full never shows a completely filled track.
pub(crate) fn render_progress(out: &mut String, message: &str, ratio: f64, viewport: Viewport) {
    let ratio = ratio.clamp(0.0, 1.0);
    let mut message = message.to_owned();
    let mut cells = BAR_WIDTH;
    if let Some(width) = viewport.width {
        // The gutter, the gaps around the track, and the percentage.
        let room = width.saturating_sub(GUTTER.len() + 8);
        cells = room
            .saturating_sub(layout::visible_width(&message))
            .clamp(MIN_BAR_WIDTH.min(room), BAR_WIDTH);
        message = layout::fitted_lines(message, room - cells, viewport.theme.ellipsis());
    }

    let mut filled = (ratio * cells as f64).round() as usize;
    if ratio > 0.0 {
        filled = filled.max(1);
    }
    if ratio < 1.0 {
        filled = filled.min(cells.saturating_sub(1));
    }
    let filled = filled.min(cells);

    let (fill, track) = match viewport.theme.glyphs {
        Glyphs::Unicode => (BAR_FILLED.0, BAR_TRACK.0),
        Glyphs::Ascii => (BAR_FILLED.1, BAR_TRACK.1),
    };
    let accent = viewport.style(viewport.theme.accent());
    let muted = viewport.style(viewport.theme.muted());
    let percent = (ratio * 100.0).round() as u32;

    let _ = writeln!(
        out,
        "{GUTTER}{message}  {accent}{}{accent:#}{muted}{}{muted:#}  {percent:>3}%",
        fill.repeat(filled),
        track.repeat(cells - filled),
    );
}

/// A single-line text input: `> label  valu_e` (with the cursor at `cursor`).
///
/// The caller gives the label, value, and a Unicode scalar (code-point) cursor
/// index; the engine draws the brand prompt marker, substitutes the mask glyph
/// for each character when `mask` is set (for passwords), and inserts the brand
/// cursor glyph at `cursor` (clamped to the end of `value`).
pub(crate) fn render_input(
    out: &mut String,
    label: &str,
    value: &str,
    cursor: usize,
    mask: bool,
    viewport: Viewport,
) {
    let theme = viewport.theme;
    let prompt = viewport.style(theme.accent());
    let marker = theme.prompt_glyph();
    let cursor_glyph = theme.cursor_glyph();

    // The cursor counts code points, so it can fall inside a combining sequence and draw it split.
    let chars: Vec<char> = value.chars().collect();
    let at = cursor.min(chars.len());
    let mut shown = String::new();
    for (index, character) in chars.iter().enumerate() {
        if index == at {
            shown.push_str(cursor_glyph);
        }
        if mask {
            shown.push_str(theme.mask_glyph());
        } else {
            shown.push(*character);
        }
    }
    if at == chars.len() {
        shown.push_str(cursor_glyph);
    }

    let _ = writeln!(out, "{GUTTER}{prompt}{marker}{prompt:#} {label}  {shown}");
}

/// A yes/no confirmation: `> label  Yes / no`, the chosen side accented, the other muted.
pub(crate) fn render_confirm(out: &mut String, label: &str, value: bool, viewport: Viewport) {
    let theme = viewport.theme;
    let prompt = viewport.style(theme.accent());
    let marker = theme.prompt_glyph();
    let accent = viewport.style(theme.accent());
    let muted = viewport.style(theme.muted());
    let (yes, no) = if value {
        (accent, muted)
    } else {
        (muted, accent)
    };

    let _ = writeln!(
        out,
        "{GUTTER}{prompt}{marker}{prompt:#} {label}  {yes}Yes{yes:#} / {no}No{no:#}",
    );
}

/// A single-choice list: a `> label` header (with the filter, when any), then one line per visible
/// item — the active item carries the accent marker, the rest are indented body text.
///
/// The engine draws the marker/highlight/indent; the caller has already narrowed `items` to the
/// filter and set `active` into them. An out-of-range `active` (an empty filtered list) simply
/// highlights nothing.
pub(crate) fn render_choice_list(
    out: &mut String,
    label: &str,
    items: &[String],
    active: usize,
    filter: Option<&str>,
    viewport: Viewport,
) {
    let theme = viewport.theme;
    let prompt = viewport.style(theme.accent());
    let marker = theme.prompt_glyph();
    let muted = viewport.style(theme.muted());

    match filter {
        Some(text) if !text.is_empty() => {
            let _ = writeln!(
                out,
                "{GUTTER}{prompt}{marker}{prompt:#} {label}  {muted}/{text}{muted:#}",
            );
        }
        _ => {
            let _ = writeln!(out, "{GUTTER}{prompt}{marker}{prompt:#} {label}");
        }
    }

    // The marker is one cell, so an inactive line pads gutter + two columns to align its item under
    // the active item's (gutter + marker + space).
    let accent = viewport.style(theme.accent());
    let window = Window::fit(items.len(), active, item_rows(viewport, 1));
    window.above(out, viewport);
    for (index, item) in window.of(items) {
        if index == active {
            let _ = writeln!(out, "{GUTTER}{accent}{marker} {item}{accent:#}");
        } else {
            let _ = writeln!(out, "{GUTTER}  {item}");
        }
    }
    window.below(out, items.len(), viewport);
}

/// The lines a windowed widget may give its items: the viewport's height less the widget's own
/// `header` lines, or `None` when the height is unbounded.
fn item_rows(viewport: Viewport, header: usize) -> Option<usize> {
    viewport.height.map(|height| height.saturating_sub(header))
}

/// Which run of a long list is drawn in a bounded number of lines, keeping the active item visible.
///
/// Stateless: the same length, active index and room always give the same window, so nothing about
/// scrolling is remembered between frames. The active item sits mid-window except near either end,
/// and a muted line counts what is hidden above and below. Below three lines there is no room for
/// those counts, so the window is items only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Window {
    start: usize,
    end: usize,
    marks: bool,
}

/// The glyphs that lead the hidden-item counts.
const MORE_ABOVE: (&str, &str) = ("\u{2191}", "^");
const MORE_BELOW: (&str, &str) = ("\u{2193}", "v");

impl Window {
    /// The window for `len` items in `rows` lines around `active`; the whole list when `rows` is
    /// `None` or the list already fits.
    pub(crate) fn fit(len: usize, active: usize, rows: Option<usize>) -> Self {
        let whole = Self {
            start: 0,
            end: len,
            marks: false,
        };
        let Some(rows) = rows else {
            return whole;
        };
        if len <= rows {
            return whole;
        }

        let marks = rows >= 3;
        let shown = if marks { rows - 2 } else { rows.max(1) };
        let active = active.min(len - 1);
        let mut start = active.saturating_sub(shown / 2).min(len - shown);
        let mut end = start + shown;
        // At either end that end's count is not drawn, so its line shows one more item instead.
        if marks && start == 0 {
            end += 1;
        } else if marks && end == len {
            start -= 1;
        }

        Self { start, end, marks }
    }

    /// The items in the window, with their indices into the whole list.
    fn of<T>(self, items: &[T]) -> impl Iterator<Item = (usize, &T)> {
        items
            .iter()
            .enumerate()
            .skip(self.start)
            .take(self.end - self.start)
    }

    /// The muted count of items hidden above the window, when there are any.
    fn above(self, out: &mut String, viewport: Viewport) {
        if self.marks && self.start > 0 {
            more(
                out,
                pick(viewport, MORE_ABOVE.0, MORE_ABOVE.1),
                self.start,
                viewport,
            );
        }
    }

    /// The muted count of items hidden below the window, when there are any.
    fn below(self, out: &mut String, len: usize, viewport: Viewport) {
        if self.marks && self.end < len {
            more(
                out,
                pick(viewport, MORE_BELOW.0, MORE_BELOW.1),
                len - self.end,
                viewport,
            );
        }
    }
}

fn more(out: &mut String, glyph: &str, hidden: usize, viewport: Viewport) {
    let muted = viewport.style(viewport.theme.muted());
    let _ = writeln!(out, "{GUTTER}  {muted}{glyph} {hidden} more{muted:#}");
}

/// Picks the Unicode or ASCII form of a widget glyph for the resolved [`Glyphs`].
fn pick(viewport: Viewport, unicode: &'static str, ascii: &'static str) -> &'static str {
    match viewport.theme.glyphs {
        Glyphs::Unicode => unicode,
        Glyphs::Ascii => ascii,
    }
}

/// Checked / unchecked checkbox glyphs (engine-owned, like box-drawing).
const CHECKBOX_ON: (&str, &str) = ("\u{2611}", "[x]");
const CHECKBOX_OFF: (&str, &str) = ("\u{2610}", "[ ]");

/// Tree expand / collapse / leaf markers.
const TREE_EXPANDED: (&str, &str) = ("\u{25be}", "v");
const TREE_COLLAPSED: (&str, &str) = ("\u{25b8}", ">");
const TREE_LEAF: (&str, &str) = ("\u{2022}", "-");

/// A multi-choice list: a `> label` header, then one line per visible item with a checkbox — checked
/// items carry the on-box, the active item carries the accent marker.
pub(crate) fn render_multi_choice_list(
    out: &mut String,
    label: &str,
    items: &[String],
    active: usize,
    selected: &[usize],
    viewport: Viewport,
) {
    let theme = viewport.theme;
    let prompt = viewport.style(theme.accent());
    let accent = viewport.style(theme.accent());
    let marker = theme.prompt_glyph();
    let on = pick(viewport, CHECKBOX_ON.0, CHECKBOX_ON.1);
    let off = pick(viewport, CHECKBOX_OFF.0, CHECKBOX_OFF.1);

    let _ = writeln!(out, "{GUTTER}{prompt}{marker}{prompt:#} {label}");
    let window = Window::fit(items.len(), active, item_rows(viewport, 1));
    window.above(out, viewport);
    for (index, item) in window.of(items) {
        let checkbox = if selected.contains(&index) { on } else { off };
        if index == active {
            let _ = writeln!(out, "{GUTTER}{accent}{marker} {checkbox} {item}{accent:#}");
        } else {
            let _ = writeln!(out, "{GUTTER}  {checkbox} {item}");
        }
    }
    window.below(out, items.len(), viewport);
}

/// The signs in a number field's bounds hint.
const RANGE: (&str, &str) = ("\u{2013}", "-");
const AT_LEAST: (&str, &str) = ("\u{2265}", ">=");
const AT_MOST: (&str, &str) = ("\u{2264}", "<=");

/// A number field: `> label  value  (min–max, step N)` — the bounds hint is muted and only shows the
/// bounds that are set.
pub(crate) fn render_number(
    out: &mut String,
    label: &str,
    value: &str,
    min: Option<f64>,
    max: Option<f64>,
    step: Option<f64>,
    viewport: Viewport,
) {
    let theme = viewport.theme;
    let prompt = viewport.style(theme.accent());
    let marker = theme.prompt_glyph();
    let muted = viewport.style(theme.muted());

    let mut hint = String::new();
    match (min, max) {
        (Some(lo), Some(hi)) => {
            let to = pick(viewport, RANGE.0, RANGE.1);
            hint.push_str(&format!("{lo}{to}{hi}"));
        }
        (Some(lo), None) => {
            let at_least = pick(viewport, AT_LEAST.0, AT_LEAST.1);
            hint.push_str(&format!("{at_least}{lo}"));
        }
        (None, Some(hi)) => {
            let at_most = pick(viewport, AT_MOST.0, AT_MOST.1);
            hint.push_str(&format!("{at_most}{hi}"));
        }
        (None, None) => {}
    }
    if let Some(step) = step {
        if !hint.is_empty() {
            hint.push_str(", ");
        }
        hint.push_str(&format!("step {step}"));
    }

    if hint.is_empty() {
        let _ = writeln!(out, "{GUTTER}{prompt}{marker}{prompt:#} {label}  {value}");
    } else {
        let _ = writeln!(
            out,
            "{GUTTER}{prompt}{marker}{prompt:#} {label}  {value}  {muted}({hint}){muted:#}",
        );
    }
}

/// A path input: the text field, then the completion suggestions muted beneath it.
pub(crate) fn render_path(
    out: &mut String,
    label: &str,
    value: &str,
    cursor: usize,
    completions: &[String],
    viewport: Viewport,
) {
    render_input(out, label, value, cursor, false, viewport);

    let muted = viewport.style(viewport.theme.muted());
    for completion in completions {
        let _ = writeln!(out, "{GUTTER}    {muted}{completion}{muted:#}");
    }
}

/// A navigable tree: one line per visible node, indented by depth, with an expand/collapse marker for
/// a branch or a leaf marker, the active row accented.
pub(crate) fn render_tree(
    out: &mut String,
    nodes: &[crate::element::TreeNode],
    cursor: usize,
    viewport: Viewport,
) {
    let accent = viewport.style(viewport.theme.accent());
    let muted = viewport.style(viewport.theme.muted());

    let window = Window::fit(nodes.len(), cursor, item_rows(viewport, 0));
    window.above(out, viewport);
    for (index, node) in window.of(nodes) {
        let marker = if node.expandable && node.expanded {
            pick(viewport, TREE_EXPANDED.0, TREE_EXPANDED.1)
        } else if node.expandable {
            pick(viewport, TREE_COLLAPSED.0, TREE_COLLAPSED.1)
        } else {
            pick(viewport, TREE_LEAF.0, TREE_LEAF.1)
        };
        let indent = "  ".repeat(node.depth.min(MAX_TREE_DEPTH));
        if index == cursor {
            let _ = writeln!(
                out,
                "{GUTTER}{indent}{accent}{marker} {}{accent:#}",
                node.label,
            );
        } else {
            let _ = writeln!(
                out,
                "{GUTTER}{indent}{muted}{marker}{muted:#} {}",
                node.label
            );
        }
    }
    window.below(out, nodes.len(), viewport);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::element::{Direction, Element, Size};
    use crate::theme::{Brand, Depth, Ground, Theme};

    fn viewport(glyphs: Glyphs, color: bool) -> Viewport {
        Viewport {
            theme: Theme::new(Depth::Full, glyphs, Ground::Dark, Brand::default()),
            color,
            width: None,
            height: None,
        }
    }

    fn strip(rendered: &str) -> String {
        let mut out = String::new();
        let mut chars = rendered.chars();
        while let Some(character) = chars.next() {
            if character != '\u{1b}' {
                out.push(character);
                continue;
            }
            for escape in chars.by_ref() {
                if escape.is_ascii_alphabetic() {
                    break;
                }
            }
        }
        out
    }

    #[test]
    fn a_spinner_draws_the_current_braille_frame_and_the_message() {
        let mut out = String::new();
        render_spinner(&mut out, "building", 0, viewport(Glyphs::Unicode, false));

        assert_eq!(out, "  \u{280b}  building\n");
    }

    /// The frame counter is monotonic; the engine wraps it into whichever set is in play. Frame 10
    /// on the ten-frame braille set is back to the first glyph.
    #[test]
    fn the_frame_counter_wraps_around_the_glyph_set() {
        let mut unicode = String::new();
        render_spinner(&mut unicode, "x", 10, viewport(Glyphs::Unicode, false));
        assert!(unicode.contains(SPINNER_UNICODE[0]), "{unicode:?}");

        let mut ascii = String::new();
        render_spinner(&mut ascii, "x", 5, viewport(Glyphs::Ascii, false));
        // 5 % 4 == 1 → the second ASCII frame.
        assert_eq!(ascii, "  \\  x\n");
    }

    /// An ASCII terminal cannot draw braille, so the spinner falls back to the baton — no Unicode
    /// frame ever reaches it.
    #[test]
    fn an_ascii_terminal_gets_the_baton_not_braille() {
        let mut out = String::new();
        render_spinner(&mut out, "waiting", 0, viewport(Glyphs::Ascii, false));

        assert_eq!(out, "  -  waiting\n");
        assert!(!SPINNER_UNICODE.iter().any(|frame| out.contains(frame)));
    }

    /// Color is the viewport's decision: the frame is accent-styled when the stream takes ANSI, and
    /// the same bytes minus the escapes when it does not.
    #[test]
    fn the_frame_is_accent_styled_only_when_the_viewport_allows_color() {
        let mut colored = String::new();
        render_spinner(&mut colored, "go", 0, viewport(Glyphs::Unicode, true));
        assert!(colored.contains('\u{1b}'), "{colored:?}");
        assert_eq!(strip(&colored), "  \u{280b}  go\n");

        let mut plain = String::new();
        render_spinner(&mut plain, "go", 0, viewport(Glyphs::Unicode, false));
        assert!(!plain.contains('\u{1b}'), "{plain:?}");
    }

    fn narrow(glyphs: Glyphs, width: usize) -> Viewport {
        Viewport {
            width: Some(width),
            ..viewport(glyphs, false)
        }
    }

    #[test]
    fn a_progress_bar_fills_proportionally_with_a_percentage() {
        let mut out = String::new();
        // 24 cells, ratio 0.5 → 12 filled, 12 track, 50%.
        render_progress(&mut out, "downloading", 0.5, narrow(Glyphs::Unicode, 80));

        assert_eq!(
            out,
            format!(
                "  downloading  {}{}   50%\n",
                "\u{2588}".repeat(12),
                "\u{2591}".repeat(12)
            ),
        );
    }

    /// Every width the message, the track and the percentage share, through the pass that cuts a line
    /// at the terminal's edge.
    #[test]
    fn a_progress_bar_keeps_its_percentage_at_every_width() {
        let bar = |message: &str, ratio: f64, width: usize| {
            let elements = [Element::progress(message, ratio)];

            crate::human::render(&elements, narrow(Glyphs::Ascii, width))
        };
        let long = "m".repeat(50);

        assert_eq!(
            bar(&long, 0.5, 80),
            format!("  {long}  {}{}   50%\n", "#".repeat(10), "-".repeat(10)),
            "the track takes the columns the message leaves"
        );
        assert_eq!(
            bar("downloading", 1.0, 40),
            format!("  downloading  {}  100%\n", "#".repeat(19)),
            "a full bar ends at the terminal's edge"
        );
        assert_eq!(
            bar(&long, 0.5, 40),
            format!("  {}...  #-   50%\n", "m".repeat(25)),
            "a message too long for the line is cut before the track is"
        );
        assert_eq!(bar("x", 0.5, 10), "       50%\n");
    }

    #[test]
    fn a_progress_bar_in_a_fitting_box_keeps_its_width_while_it_runs() {
        let beside = |bar: Element| {
            let children = vec![(Size::Fit, bar), (Size::Grow(1), Element::line("| next"))];
            let row = Element::Layout {
                direction: Direction::Row,
                gap: 1,
                children,
            };

            crate::human::render(&[row], narrow(Glyphs::Ascii, 80))
        };

        for (ratio, track, percent) in [
            (0.05, format!("#{}", "-".repeat(23)), "  5%"),
            (0.5, format!("{}{}", "#".repeat(12), "-".repeat(12)), " 50%"),
            (1.0, "#".repeat(24), "100%"),
        ] {
            let bar = Element::progress("copying", ratio);
            let nested = Element::Layout {
                direction: Direction::Column,
                gap: 0,
                children: vec![(Size::Fit, bar.clone())],
            };

            for drawn in [beside(bar), beside(nested)] {
                assert!(
                    drawn.starts_with(&format!("  copying  {track}  {percent} ")),
                    "{drawn:?}"
                );
                assert_eq!(drawn.find("| next"), Some(42), "{drawn:?}");
            }
        }
    }

    /// The ratio is clamped, and the fill never lies: a non-zero ratio shows at least one cell, and
    /// anything below full leaves at least one track cell (never a full bar until actually done).
    #[test]
    fn a_progress_bar_never_lies_about_completion() {
        let mut over = String::new();
        render_progress(&mut over, "x", 1.5, narrow(Glyphs::Unicode, 40));
        assert!(over.contains("100%"), "{over:?}");
        assert!(
            !over.contains('\u{2591}'),
            "full bar has no track: {over:?}"
        );

        let mut tiny = String::new();
        render_progress(&mut tiny, "x", 0.001, narrow(Glyphs::Unicode, 40));
        assert!(
            tiny.contains('\u{2588}'),
            "a nonzero ratio shows at least one cell: {tiny:?}"
        );

        let mut almost = String::new();
        render_progress(&mut almost, "x", 0.999, narrow(Glyphs::Unicode, 40));
        assert!(
            almost.contains('\u{2591}'),
            "below full keeps a track cell: {almost:?}"
        );
    }

    #[test]
    fn a_progress_bar_falls_back_to_ascii_hashes() {
        let mut out = String::new();
        render_progress(&mut out, "x", 0.5, narrow(Glyphs::Ascii, 40));

        assert!(out.contains('#') && out.contains('-'), "{out:?}");
        assert!(!out.contains('\u{2588}'), "{out:?}");
    }

    #[test]
    fn an_input_field_shows_the_cursor_between_graphemes() {
        let mut out = String::new();
        render_input(
            &mut out,
            "name",
            "grace",
            2,
            false,
            viewport(Glyphs::Ascii, false),
        );

        // ASCII prompt marker ">", cursor "_" between "gr" and "ace".
        assert_eq!(out, "  > name  gr_ace\n");
    }

    #[test]
    fn an_input_cursor_sits_at_the_end_when_the_index_is_past_the_value() {
        let mut out = String::new();
        render_input(
            &mut out,
            "name",
            "grace",
            99,
            false,
            viewport(Glyphs::Ascii, false),
        );

        assert_eq!(out, "  > name  grace_\n");
    }

    #[test]
    fn a_masked_input_hides_every_character_but_still_shows_the_cursor() {
        let mut out = String::new();
        render_input(
            &mut out,
            "pass",
            "secret",
            6,
            true,
            viewport(Glyphs::Ascii, false),
        );

        // Six masked chars (ascii "*"), cursor at the end.
        assert_eq!(out, "  > pass  ******_\n");
    }

    /// A multi-byte code point counts once and is never split.
    #[test]
    fn an_input_cursor_is_code_point_indexed() {
        let mut out = String::new();
        // "café" is 4 code points (é is one); cursor index 3 sits before 'é'.
        render_input(
            &mut out,
            "x",
            "caf\u{e9}",
            3,
            false,
            viewport(Glyphs::Ascii, false),
        );

        assert_eq!(out, "  > x  caf_\u{e9}\n");
    }

    #[test]
    fn a_confirm_accents_the_chosen_side() {
        let mut yes = String::new();
        render_confirm(&mut yes, "proceed?", true, viewport(Glyphs::Ascii, false));
        assert_eq!(yes, "  > proceed?  Yes / No\n");

        let mut no = String::new();
        render_confirm(&mut no, "proceed?", false, viewport(Glyphs::Ascii, false));
        assert_eq!(no, "  > proceed?  Yes / No\n");

        // With color, only the chosen side carries the accent escape.
        let view = viewport(Glyphs::Unicode, true);
        let accent = view.style(view.theme.accent());
        let mut colored = String::new();
        render_confirm(&mut colored, "p", true, view);
        assert!(
            colored.contains(&format!("{accent}Yes{accent:#}")),
            "{colored:?}"
        );
    }

    #[test]
    fn a_choice_list_marks_the_active_item_and_indents_the_rest() {
        let mut out = String::new();
        render_choice_list(
            &mut out,
            "pick",
            &["red".into(), "green".into(), "blue".into()],
            1,
            None,
            viewport(Glyphs::Ascii, false),
        );

        assert_eq!(out, "  > pick\n    red\n  > green\n    blue\n");
    }

    #[test]
    fn a_choice_list_shows_the_filter_in_the_header() {
        let mut out = String::new();
        render_choice_list(
            &mut out,
            "pick",
            &["green".into()],
            0,
            Some("gr"),
            viewport(Glyphs::Ascii, false),
        );

        assert_eq!(out, "  > pick  /gr\n  > green\n");
    }

    /// An empty filtered list (active out of range) highlights nothing and just shows the header.
    #[test]
    fn a_choice_list_with_no_matches_highlights_nothing() {
        let mut out = String::new();
        render_choice_list(
            &mut out,
            "pick",
            &[],
            0,
            Some("zzz"),
            viewport(Glyphs::Ascii, false),
        );

        assert_eq!(out, "  > pick  /zzz\n");
    }

    #[test]
    fn a_multi_choice_list_shows_checkboxes_and_the_active_marker() {
        let mut out = String::new();
        render_multi_choice_list(
            &mut out,
            "toppings",
            &["cheese".into(), "onion".into(), "olive".into()],
            0,
            &[0, 2],
            viewport(Glyphs::Ascii, false),
        );

        // cheese active + checked; onion inactive unchecked; olive inactive checked.
        assert_eq!(
            out,
            "  > toppings\n  > [x] cheese\n    [ ] onion\n    [x] olive\n",
        );
    }

    #[test]
    fn a_number_field_shows_the_value_and_a_bounds_hint() {
        let mut out = String::new();
        render_number(
            &mut out,
            "count",
            "5",
            Some(0.0),
            Some(10.0),
            Some(1.0),
            viewport(Glyphs::Ascii, false),
        );
        assert_eq!(out, "  > count  5  (0-10, step 1)\n");

        let mut bare = String::new();
        render_number(
            &mut bare,
            "n",
            "42",
            None,
            None,
            None,
            viewport(Glyphs::Ascii, false),
        );
        assert_eq!(bare, "  > n  42\n");
    }

    #[test]
    fn a_bounds_hint_uses_the_terminals_glyph_set() {
        for (min, max, unicode, ascii) in [
            (Some(1.0), Some(9.0), "1\u{2013}9", "1-9"),
            (Some(1.0), None, "\u{2265}1", ">=1"),
            (None, Some(9.0), "\u{2264}9", "<=9"),
        ] {
            for (glyphs, hint) in [(Glyphs::Unicode, unicode), (Glyphs::Ascii, ascii)] {
                let mut out = String::new();
                render_number(&mut out, "n", "5", min, max, None, viewport(glyphs, false));

                assert!(out.ends_with(&format!("  5  ({hint})\n")), "{out:?}");
            }
        }
    }

    #[test]
    fn a_path_field_lists_completions_under_the_input() {
        let mut out = String::new();
        render_path(
            &mut out,
            "file",
            "src/",
            4,
            &["src/lib.rs".into(), "src/main.rs".into()],
            viewport(Glyphs::Ascii, false),
        );

        assert_eq!(
            out,
            "  > file  src/_\n      src/lib.rs\n      src/main.rs\n"
        );
    }

    #[test]
    fn a_tree_indents_by_depth_with_expand_and_leaf_markers() {
        use crate::element::TreeNode;
        let nodes = vec![
            TreeNode {
                label: "src".into(),
                depth: 0,
                expandable: true,
                expanded: true,
            },
            TreeNode {
                label: "lib.rs".into(),
                depth: 1,
                expandable: false,
                expanded: false,
            },
            TreeNode {
                label: "vendor".into(),
                depth: 0,
                expandable: true,
                expanded: false,
            },
        ];
        let mut out = String::new();
        render_tree(&mut out, &nodes, 1, viewport(Glyphs::Ascii, false));

        // src expanded (v), lib.rs a leaf (-) + active, vendor collapsed (>).
        assert_eq!(out, "  v src\n    - lib.rs\n  > vendor\n");
    }

    #[test]
    fn direct_tree_depth_is_clamped_before_indent_allocation() {
        use crate::element::TreeNode;

        let mut out = String::new();
        render_tree(
            &mut out,
            &[TreeNode {
                label: "leaf".into(),
                depth: usize::MAX,
                expandable: false,
                expanded: false,
            }],
            0,
            viewport(Glyphs::Ascii, false),
        );

        assert_eq!(out.matches("  ").count(), MAX_TREE_DEPTH + 1);
        assert!(out.ends_with("- leaf\n"));
    }

    #[test]
    fn a_window_keeps_every_item_accounted_for_and_the_active_one_inside() {
        for len in [4, 5, 10, 200] {
            for rows in 1..12 {
                for active in 0..len {
                    let window = Window::fit(len, active, Some(rows));
                    let above = usize::from(window.marks && window.start > 0);
                    let below = usize::from(window.marks && window.end < len);
                    let drawn = window.end - window.start + above + below;

                    assert!(
                        (window.start..window.end).contains(&active),
                        "len {len} rows {rows} active {active}: {window:?}"
                    );
                    assert!(
                        drawn <= rows.max(1),
                        "len {len} rows {rows} active {active} draws {drawn}: {window:?}"
                    );
                    if len > rows && rows >= 3 {
                        assert_eq!(drawn, rows, "a window uses all its room: {window:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn an_unbounded_or_roomy_window_is_the_whole_list() {
        let whole = Window {
            start: 0,
            end: 7,
            marks: false,
        };
        assert_eq!(Window::fit(7, 3, None), whole);
        assert_eq!(Window::fit(7, 3, Some(7)), whole);
    }
}
