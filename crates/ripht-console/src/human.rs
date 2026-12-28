//! Returns a `String` rather than writing, so the layout is testable without a
//! terminal. The viewport says whether the destination accepts styling, so a
//! pipe receives plain text.
//!
//! The look is a rule down the left with the content indented past it: legible
//! at a glance, cheap to scan, and the same layout the interactive prompts
//! draw, so a run that mixes the two looks like one tool.

use std::borrow::Cow;
use std::fmt::Write;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::element::{
    Align, Column, Element, Level, Role, RuleStatus, StatusEmphasis, Text, Tone, layout_depth_error,
};
use crate::layout;
use crate::terminal::Viewport;
use crate::theme::{Glyphs, Theme};

/// Columns held back for the rule and its padding.
const GUTTER: &str = "  ";
const RULE_WIDTH: usize = 5;
/// The tone glyph and its gap, before a status or a message.
const STATUS_PREFIX_WIDTH: usize = 3;
const UNMEASURED_CHILD_ROOM: usize = 88;
/// The fewest columns a body folds into. With less room, folding stacks a word a few letters per
/// line down the screen, so the body is cut to one line ending in the theme's ellipsis instead.
const MIN_FOLD_ROOM: usize = 8;

/// Returns byte ranges whose ends are grapheme boundaries.
///
/// Display width and grapheme boundaries are separate concerns: `unicode-width`
/// measures how a sequence occupies terminal columns, and `unicode-segmentation`
/// finds where a user-perceived character can be cut. Measuring each candidate
/// slice keeps the width rules for emoji sequences in one place and keeps a
/// fold from splitting a ZWJ sequence or combining mark.
fn fold_spans(value: &str, room: usize) -> Vec<(usize, usize)> {
    let mut lines = Vec::new();

    walk_fold(value, room, |start, end| lines.push((start, end)));

    lines
}

/// How a body is laid into `room` columns: the byte ranges of its lines, and whether the one line is
/// cut short, so its writer ends it in the ellipsis.
///
/// A body with fewer than [`MIN_FOLD_ROOM`] columns that does not fit is cut to one line, the
/// ellipsis included, from its first non-space; when even the ellipsis does not fit, it keeps what
/// does, which with no room at all is nothing. A body of only spaces draws no line, as folding it does.
fn body_spans(value: &str, room: usize, ellipsis: &str) -> (Vec<(usize, usize)>, bool) {
    if room >= MIN_FOLD_ROOM || value.width() <= room {
        return (fold_spans(value, room), false);
    }

    let start = value.len() - value.trim_start_matches(' ').len();
    if start == value.len() {
        return (Vec::new(), false);
    }

    let cut = ellipsis.width() < room;
    let keep = if cut { room - ellipsis.width() } else { room };
    let mut end = start;
    let mut used = 0;
    for (offset, grapheme) in value[start..].grapheme_indices(true) {
        used += grapheme.width();
        if used > keep {
            break;
        }
        end = start + offset + grapheme.len();
    }

    (
        vec![(start, start + value[start..end].trim_end().len())],
        cut,
    )
}

/// The theme's ellipsis, muted, ending a cut body line.
fn push_ellipsis(out: &mut String, viewport: Viewport) {
    let muted = viewport.style(viewport.theme.muted());
    let _ = write!(out, "{muted}{}{muted:#}", viewport.theme.ellipsis());
}

/// Breaks `value` into lines of at most `room` columns, emitting each line's byte range.
///
/// Without this, a long value runs past the edge and the terminal breaks it
/// wherever the edge falls, with no indent marking the continuation. Breaking
/// here lets each writer indent the continuation, preferring a space so words
/// stay whole; a value with no spaces (a path, a fully-qualified name) is
/// broken wherever it runs out of room.
fn walk_fold<F>(value: &str, room: usize, mut emit: F)
where
    F: FnMut(usize, usize),
{
    if room == 0 || value.width() <= room {
        emit(0, value.len());
        return;
    }

    let mut start = 0;
    let mut space = None;
    for (offset, grapheme) in value.grapheme_indices(true) {
        let end = offset + grapheme.len();

        if grapheme == " " {
            // A space sitting at the head of a line is the break just taken.
            if offset == start {
                start = end;
                continue;
            }

            // A space that does not fit is simply where the line ends, and it is
            // consumed by the break rather than carried to the next line.
            if value[start..end].width() > room {
                emit_line(&mut emit, value, start, offset);
                start = end;
                space = None;
                continue;
            }

            space = Some(offset);
        }

        if value[start..end].width() > room && offset != start {
            // Break at the last space if the line has one; otherwise mid-word,
            // because a word with no room anywhere is still better shown broken
            // than run past the edge.
            if let Some(at) = space.filter(|at| *at > start) {
                emit_line(&mut emit, value, start, at);
                start = at + 1;
            }

            // A break at a previous space may still leave text before the
            // current grapheme. Give that text its own line before accepting
            // the indivisible grapheme on a fresh line.
            if start < offset && value[start..end].width() > room {
                emit_line(&mut emit, value, start, offset);
                start = offset;
            }

            space = None;
        }
    }

    emit_line(&mut emit, value, start, value.len());
}

fn emit_line<F>(emit: &mut F, value: &str, start: usize, end: usize)
where
    F: FnMut(usize, usize),
{
    let trimmed = value[start..end].trim_end_matches(' ');

    if !trimmed.is_empty() {
        emit(start, start + trimmed.len());
    }
}

/// Writes a label and its value, folded, with continuations under the value.
fn write_field(out: &mut String, label: &str, widest: usize, value: &Text, viewport: Viewport) {
    let theme = viewport.theme;
    let mark = viewport.style(theme.mark());
    let indent = GUTTER.width() + widest + 2;
    let room = viewport
        .width
        .map_or(usize::MAX, |width| width.saturating_sub(indent));
    let gap = " ".repeat(widest.saturating_sub(label.width()));
    let (lines, cut) = body_spans(&value.text, room, theme.ellipsis());
    let hanging = if lines.len() > 1 {
        " ".repeat(indent)
    } else {
        String::new()
    };

    for (line, (start, end)) in lines.into_iter().enumerate() {
        if line == 0 {
            let _ = write!(out, "{GUTTER}{mark}{label}{mark:#}{gap}  ");
        } else {
            out.push_str(&hanging);
        }
        paint(out, value, start, end, viewport);
        if cut {
            push_ellipsis(out, viewport);
        }
        out.push('\n');
    }
}

/// Turns a tree of elements into styled text, laid out for `viewport`.
///
/// The one place layout happens. Whether the result carries ANSI styling is the
/// viewport's decision, so a native caller and a terminal are handed the same
/// bytes for the same content.
///
/// # Examples
///
/// ```rust
/// use ripht_console::element::{Element, Tone};
/// use ripht_console::human;
/// use ripht_console::terminal::Viewport;
/// use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
///
/// let viewport = Viewport {
///     theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
///     color: false,
///     width: Some(50),
///     height: None,
/// };
///
/// let text = human::render(
///     &[
///         Element::title("Checks"),
///         Element::status(Tone::Success, "all checks passed"),
///     ],
///     viewport,
/// );
///
/// assert!(text.contains("> Checks"));
/// assert!(text.contains("*  all checks passed"));
/// assert!(!text.contains('\u{1b}'));
/// ```
pub fn render(elements: &[Element], viewport: Viewport) -> String {
    let needs_flattening = elements.iter().try_fold(false, |needed, element| {
        element
            .needs_flattening(0)
            .map(|element_needs_it| needed || element_needs_it)
    });
    let elements: Cow<'_, [Element]> = match needs_flattening {
        Ok(false) => Cow::Borrowed(elements),
        Ok(true) => Cow::Owned(elements.iter().cloned().map(Element::flattened).collect()),
        Err(_) => Cow::Owned(vec![Element::message(Tone::Error, layout_depth_error())]),
    };
    let rendered = match viewport.height {
        None => whole(&elements, viewport),
        Some(height) => fit(&elements, viewport.with_height(None), height),
    };

    match viewport.width {
        Some(width) => layout::fitted_lines(rendered, width, viewport.theme.ellipsis()),
        None => rendered,
    }
}

fn whole(elements: &[Element], viewport: Viewport) -> String {
    let mut out = String::new();

    for element in elements {
        write_element(&mut out, element, viewport);
    }

    out
}

/// Fits a frame into `height` lines.
///
/// A frame that fits is drawn whole. Otherwise the lines the other elements need are set aside, and
/// what is left is shared among the long lists, the smallest first, each windowed around its active
/// item. Whatever still does not fit (a frame of many short elements, or a tiny height) is cut at
/// the bottom, with a muted line counting what was cut.
fn fit(elements: &[Element], viewport: Viewport, height: usize) -> String {
    let lines = |rendered: &str| rendered.matches('\n').count();
    let one =
        |element: &Element, viewport: Viewport| whole(std::slice::from_ref(element), viewport);

    // A long list is drawn only once its room is known: its natural height is its header plus one
    // line per item, so a ten-thousand-item list costs a count here, not ten thousand lines. A layout's
    // children are drawn once to count its lines, and those drawings are kept, by the layout's index,
    // for drawing it into its share.
    let mut pieces: Vec<Option<String>> = elements
        .iter()
        .map(|element| (!is_windowed(element)).then(|| one(element, viewport)))
        .collect();
    let mut kept: Vec<(usize, layout::Measured)> = Vec::new();
    let natural: Vec<usize> = elements
        .iter()
        .zip(&pieces)
        .enumerate()
        .map(|(index, (element, piece))| match piece.as_deref() {
            Some(piece) => lines(piece),
            None => {
                let (count, measured) = listed_lines(element, viewport);
                kept.extend(measured.map(|measured| (index, measured)));
                count
            }
        })
        .collect();

    if natural.iter().copied().fold(0_usize, usize::saturating_add) > height {
        let fixed = (0..elements.len())
            .filter(|&index| !is_windowed(&elements[index]))
            .map(|index| natural[index])
            .fold(0_usize, usize::saturating_add);
        let mut lists: Vec<usize> = (0..elements.len())
            .filter(|&index| is_windowed(&elements[index]))
            .collect();
        lists.sort_by_key(|&index| natural[index]);

        let mut room = height.saturating_sub(fixed);
        for (taken, &index) in lists.iter().enumerate() {
            let share = (room / (lists.len() - taken)).min(natural[index]);
            room -= share;
            pieces[index] = Some(windowed_piece(
                &elements[index],
                viewport.with_height(Some(share)),
                kept_for(&mut kept, index),
            ));
        }
    }

    let framed: String = elements
        .iter()
        .zip(pieces)
        .enumerate()
        .map(|(index, (element, piece))| {
            piece.unwrap_or_else(|| windowed_piece(element, viewport, kept_for(&mut kept, index)))
        })
        .collect();

    clip(framed, height, viewport)
}

/// The drawings kept for the layout at `index`, if it is one.
fn kept_for(kept: &mut [(usize, layout::Measured)], index: usize) -> Option<&mut layout::Measured> {
    kept.iter_mut()
        .find(|(at, _)| *at == index)
        .map(|(_, measured)| measured)
}

/// A windowed element drawn to `viewport`, a layout from the drawings its count already made.
fn windowed_piece(
    element: &Element,
    viewport: Viewport,
    measured: Option<&mut layout::Measured>,
) -> String {
    match (element, measured) {
        (
            Element::Layout {
                direction,
                gap,
                children,
            },
            Some(measured),
        ) => {
            let mut out = String::new();
            layout::render_measured(&mut out, *direction, *gap, children, viewport, measured);
            out
        }
        _ => whole(std::slice::from_ref(element), viewport),
    }
}

/// The lines a windowed element takes when drawn whole (a choice list's header and items, a tree's
/// nodes, or whatever a layout draws with no height limit), and the drawings a layout made counting.
fn listed_lines(element: &Element, viewport: Viewport) -> (usize, Option<layout::Measured>) {
    match element {
        Element::ChoiceList { items, .. } | Element::MultiChoiceList { items, .. } => {
            (items.len().saturating_add(1), None)
        }
        Element::Tree { nodes, .. } => (nodes.len(), None),
        Element::Layout {
            direction,
            gap,
            children,
        } => {
            let mut measured = layout::Measured::default();
            let lines = layout::natural_lines(*direction, *gap, children, viewport, &mut measured);
            (lines, Some(measured))
        }
        _ => (0, None),
    }
}

/// Whether an element draws a list the engine windows to a height.
pub(crate) fn is_windowed(element: &Element) -> bool {
    matches!(
        element,
        Element::ChoiceList { .. }
            | Element::MultiChoiceList { .. }
            | Element::Tree { .. }
            | Element::Layout { .. }
    )
}

/// Keeps the first `height` lines of `rendered`; past that, the last kept line counts the cut ones.
fn clip(rendered: String, height: usize, viewport: Viewport) -> String {
    if rendered.matches('\n').count() <= height {
        return rendered;
    }

    clipped(&rendered, height, viewport)
}

/// `rendered` cut to `height` lines as [`clip`] cuts it.
pub(crate) fn clipped(rendered: &str, height: usize, viewport: Viewport) -> String {
    let total = rendered.matches('\n').count();
    if total <= height {
        return rendered.to_owned();
    }
    if height == 0 {
        return String::new();
    }

    let keep = height - 1;
    let mut out: String = rendered.split_inclusive('\n').take(keep).collect();
    let muted = viewport.style(viewport.theme.muted());
    let ellipsis = match viewport.theme.glyphs {
        Glyphs::Unicode => "\u{2026}",
        Glyphs::Ascii => "...",
    };
    if keep == 0 {
        // One line: a count alone would hide everything, so the first line stays, cut to leave room
        // for the ellipsis that marks what follows.
        let first = rendered.lines().next().unwrap_or_default();
        let room = viewport
            .width
            .map(|width| width.saturating_sub(ellipsis.width()));
        let shown = match room {
            Some(room) if layout::visible_width(first) > room => layout::fitted(first, room),
            _ => first.to_string(),
        };

        return format!("{shown}{muted}{ellipsis}{muted:#}\n");
    }
    let _ = writeln!(
        out,
        "{GUTTER}{muted}{ellipsis} {} more lines{muted:#}",
        total - keep
    );

    out
}

fn write_element(out: &mut String, element: &Element, viewport: Viewport) {
    match element {
        Element::Heading { text, level } => write_heading(out, text, *level, viewport),
        Element::Facts { title, rows } => write_facts(out, title.as_deref(), rows, viewport),
        Element::Table {
            columns,
            rows,
            hidden,
        } => write_table(out, columns, rows, *hidden, viewport),
        Element::Status {
            tone,
            emphasis,
            subject,
            detail,
        } => write_status(out, *tone, *emphasis, subject, detail.as_deref(), viewport),
        Element::Listing {
            title,
            items,
            hidden,
        } => write_listing(out, title.as_deref(), items, *hidden, viewport),
        Element::Child { text } => write_child(out, text, viewport),
        Element::Line { text } => write_line(out, text, viewport),
        Element::Rule { status } => write_rule(out, status.as_ref(), viewport),
        Element::Message { tone, text, hint } => {
            write_message(out, *tone, text, hint.as_deref(), viewport);
        }
        Element::Spinner { message, frame } => {
            crate::widget::render_spinner(out, message, *frame, viewport);
        }
        Element::Progress { message, ratio } => {
            crate::widget::render_progress(out, message, *ratio, viewport);
        }
        Element::InputField {
            label,
            value,
            cursor,
            mask,
        } => {
            crate::widget::render_input(out, label, value, *cursor, *mask, viewport);
        }
        Element::Confirm { label, value } => {
            crate::widget::render_confirm(out, label, *value, viewport);
        }
        Element::ChoiceList {
            label,
            items,
            active,
            filter,
        } => {
            crate::widget::render_choice_list(
                out,
                label,
                items,
                *active,
                filter.as_deref(),
                viewport,
            );
        }
        Element::MultiChoiceList {
            label,
            items,
            active,
            selected,
        } => {
            crate::widget::render_multi_choice_list(out, label, items, *active, selected, viewport);
        }
        Element::NumberField {
            label,
            value,
            min,
            max,
            step,
        } => {
            crate::widget::render_number(out, label, value, *min, *max, *step, viewport);
        }
        Element::PathField {
            label,
            value,
            cursor,
            completions,
        } => {
            crate::widget::render_path(out, label, value, *cursor, completions, viewport);
        }
        Element::Tree { nodes, cursor } => {
            crate::widget::render_tree(out, nodes, *cursor, viewport);
        }
        Element::Layout {
            direction,
            gap,
            children,
        } => crate::layout::render(out, *direction, *gap, children, viewport),
    }
}

fn write_heading(out: &mut String, text: &str, level: Level, viewport: Viewport) {
    let theme = viewport.theme;
    let mark = viewport.style(theme.mark());

    match level {
        Level::Title => {
            out.push('\n');
            let _ = writeln!(out, "{GUTTER}{mark}{} {text}{mark:#}\n", theme.chevron());
        }
        Level::Section => {
            let _ = writeln!(out, "{GUTTER}{mark}{text}{mark:#}");
        }
    }
}

fn write_facts(out: &mut String, title: Option<&str>, rows: &[(String, Text)], viewport: Viewport) {
    if let Some(title) = title {
        write_heading(out, title, Level::Section, viewport);
    }

    let widest = rows
        .iter()
        .map(|(key, _)| key.width())
        .max()
        .unwrap_or_default();

    for (key, value) in rows {
        write_field(out, key, widest, value, viewport);
    }
}

fn write_rule(out: &mut String, status: Option<&RuleStatus>, viewport: Viewport) {
    let theme = viewport.theme;
    let mark = viewport.style(theme.mark());
    let rule = viewport.style(theme.rule());
    let room = viewport
        .width
        .map_or(RULE_WIDTH, |width| width.saturating_sub(GUTTER.width() + 2));
    let divider = theme.divider().repeat(RULE_WIDTH.min(room));

    if divider.is_empty() && status.is_none() {
        return;
    }

    if status.is_some() {
        out.push('\n');
    }

    let _ = write!(
        out,
        "{GUTTER}{mark}{}{mark:#} {rule}{divider}{rule:#}",
        theme.chevron()
    );

    let Some(status) = status else {
        out.push('\n');

        return;
    };

    let tone = tone_style(status.tone, viewport);
    let muted = viewport.style(theme.muted());
    let value = status
        .detail
        .as_ref()
        .map(|detail| format!("{}  {detail}", status.subject))
        .unwrap_or_else(|| status.subject.clone());
    let subject_end = status.subject.len();
    let detail_start = status.detail.as_ref().map(|_| status.subject.len() + 2);
    let prefix_width = GUTTER.width() + theme.chevron().width() + 1 + divider.width() + 2;
    let room = viewport
        .width
        .map_or(usize::MAX, |width| width.saturating_sub(prefix_width));

    let (lines, cut) = body_spans(&value, room, theme.ellipsis());
    for (line, (start, end)) in lines.into_iter().enumerate() {
        if line == 0 {
            out.push_str("  ");
        } else {
            out.push_str(&" ".repeat(prefix_width));
        }

        let subject_split = subject_end.clamp(start, end);
        if start < subject_split {
            let _ = write!(out, "{tone}{}{tone:#}", &value[start..subject_split]);
        }

        let detail_split = detail_start.map_or(end, |offset| offset.clamp(start, end));
        if subject_split < detail_split {
            out.push_str(&value[subject_split..detail_split]);
        }
        if detail_split < end {
            let _ = write!(out, "{muted}{}{muted:#}", &value[detail_split..end]);
        }
        if cut {
            push_ellipsis(out, viewport);
        }
        out.push('\n');
    }

    out.push('\n');
}

fn write_table(
    out: &mut String,
    columns: &[Column],
    rows: &[Vec<Text>],
    hidden: usize,
    viewport: Viewport,
) {
    let theme = viewport.theme;
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            rows.iter()
                .filter_map(|row| row.get(index))
                .map(|cell| cell.text.width())
                .chain(std::iter::once(column.label.width()))
                .max()
                .unwrap_or_default()
        })
        .collect();

    if !viewport.fits(grid_width(&widths)) {
        return write_stacked(out, columns, rows, hidden, viewport);
    }

    let mark = viewport.style(theme.mark());
    let mut header = String::new();

    for (index, column) in columns.iter().enumerate() {
        header.push_str(&pad(&column.label, widths[index], column.align));
        header.push_str("  ");
    }

    let _ = writeln!(out, "{GUTTER}{mark}{}{mark:#}", header.trim_end());

    // A left-aligned final column is written unpadded: its padding would be
    // trailing spaces *inside* the styling, where trimming the assembled line
    // cannot reach them, since the reset sequence sits after the padding, not
    // before it. A right-aligned final column keeps its padding, since that
    // padding is leading and does the aligning.
    let last = columns.len().saturating_sub(1);
    let ragged = columns
        .last()
        .is_some_and(|column| column.align == Align::Start);

    for row in rows {
        let mut line = String::new();

        for (index, column) in columns.iter().enumerate() {
            let cell = row.get(index);
            let text = cell.map(|cell| cell.text.as_str()).unwrap_or_default();
            let padding = if index == last && ragged {
                String::new()
            } else {
                " ".repeat(widths[index].saturating_sub(text.width()))
            };
            if column.align == Align::End {
                line.push_str(&padding);
            }
            if let Some(cell) = cell {
                paint(&mut line, cell, 0, cell.text.len(), viewport);
            }
            if column.align == Align::Start {
                line.push_str(&padding);
            }

            if index != last {
                line.push_str("  ");
            }
        }

        let _ = writeln!(out, "{GUTTER}{line}");
    }

    write_hidden(out, hidden, "row", viewport);
}

/// The columns a grid needs: the gutter, every column, and the gaps between.
fn grid_width(widths: &[usize]) -> usize {
    let gaps = widths.len().saturating_sub(1).saturating_mul(2);
    let cells = widths.iter().copied().fold(0_usize, usize::saturating_add);

    GUTTER.width().saturating_add(cells).saturating_add(gaps)
}

/// A table too wide for its terminal, as one record per row.
///
/// A column that overflows a grid takes every column after it with it,
/// wrapping with no gutter or alignment. Stacking avoids this: each column
/// label sits inline beside its value, one field per line, so nothing is
/// shortened or dropped.
///
/// Column alignment does not carry over, since it compares a value against
/// its neighbors above and below, and stacked rows have none.
fn write_stacked(
    out: &mut String,
    columns: &[Column],
    rows: &[Vec<Text>],
    hidden: usize,
    viewport: Viewport,
) {
    let theme = viewport.theme;
    let widest = columns
        .iter()
        .map(|column| column.label.width())
        .max()
        .unwrap_or_default();

    let rule = viewport.style(theme.rule());
    let divider = theme.divider().repeat(divider_width(viewport));
    let empty = Text::new("");

    for (index, row) in rows.iter().enumerate() {
        if index > 0 && !divider.is_empty() {
            let _ = writeln!(out, "{GUTTER}{rule}{divider}{rule:#}");
        }

        // Indexed rather than zipped: a row with fewer cells than there are
        // columns must still show the column, empty, or the reader cannot tell
        // a missing value from a missing column.
        for (position, column) in columns.iter().enumerate() {
            let cell = row.get(position).unwrap_or(&empty);

            write_field(out, &column.label, widest, cell, viewport);
        }
    }

    write_hidden(out, hidden, "row", viewport);
}

/// How long the line between two records is.
///
/// Long enough to read as a separator and short enough not to read as a border.
/// Below a handful of columns there is no room for either, and nothing is drawn.
fn divider_width(viewport: Viewport) -> usize {
    const PREFERRED: usize = 32;
    const FLOOR: usize = 8;

    let room = viewport
        .width
        .map_or(PREFERRED, |width| width.saturating_sub(GUTTER.width()));

    if room < FLOOR { 0 } else { PREFERRED.min(room) }
}

fn write_status(
    out: &mut String,
    tone: Tone,
    emphasis: StatusEmphasis,
    subject: &str,
    detail: Option<&str>,
    viewport: Viewport,
) {
    let theme = viewport.theme;
    let style = tone_style(tone, viewport);
    let glyph = tone_glyph(tone, viewport.theme);
    let muted = viewport.style(theme.muted());
    let subject_style = match emphasis {
        StatusEmphasis::Marker => viewport.style(theme.body()),
        StatusEmphasis::Subject => style,
    };
    let value = detail
        .map(|detail| format!("{subject}  {detail}"))
        .unwrap_or_else(|| subject.to_owned());
    let subject_end = subject.len();
    let detail_start = detail.map(|_| subject.len() + 2);

    let (lines, cut) = body_spans(
        &value,
        body_room(viewport, STATUS_PREFIX_WIDTH),
        theme.ellipsis(),
    );
    for (line, (start, end)) in lines.into_iter().enumerate() {
        if line == 0 {
            let _ = write!(out, "{GUTTER}{style}{glyph}{style:#}  ");
        } else {
            out.push_str(&" ".repeat(GUTTER.width() + STATUS_PREFIX_WIDTH));
        }

        let subject_split = subject_end.clamp(start, end);
        if start < subject_split {
            let _ = write!(
                out,
                "{subject_style}{}{subject_style:#}",
                &value[start..subject_split],
            );
        }

        let detail_split = detail_start.map_or(end, |offset| offset.clamp(start, end));
        if subject_split < detail_split {
            out.push_str(&value[subject_split..detail_split]);
        }
        if detail_split < end {
            let _ = write!(out, "{muted}{}{muted:#}", &value[detail_split..end]);
        }
        if cut {
            push_ellipsis(out, viewport);
        }

        out.push('\n');
    }
}

/// The columns left for a body after its marker and indent.
fn body_room(viewport: Viewport, indent: usize) -> usize {
    viewport.width.map_or(usize::MAX, |width| {
        width.saturating_sub(GUTTER.width() + indent)
    })
}

fn write_listing(
    out: &mut String,
    title: Option<&str>,
    items: &[Text],
    hidden: usize,
    viewport: Viewport,
) {
    let theme = viewport.theme;
    if let Some(title) = title {
        write_heading(out, title, Level::Section, viewport);
    }

    let rule = viewport.style(theme.rule());

    let glyph = theme.rule_glyph();
    let indent = GUTTER.width() + glyph.width() + 1;

    for item in items {
        let room = body_room(viewport, glyph.width() + 1);
        let (lines, cut) = body_spans(&item.text, room, theme.ellipsis());
        for (line, (start, end)) in lines.into_iter().enumerate() {
            if line == 0 {
                let _ = write!(out, "{GUTTER}{rule}{glyph}{rule:#} ");
            } else {
                out.push_str(&" ".repeat(indent));
            }
            paint(out, item, start, end, viewport);
            if cut {
                push_ellipsis(out, viewport);
            }
            out.push('\n');
        }
    }

    write_hidden(out, hidden, "item", viewport);
}

fn write_child(out: &mut String, text: &Text, viewport: Viewport) {
    let theme = viewport.theme;
    let marker = theme.child_glyph();
    let marker_style = viewport.style(theme.muted());
    let leading = GUTTER.width() + 2;
    let hanging = leading + marker.width() + 1;
    let room = viewport
        .width
        .map_or(UNMEASURED_CHILD_ROOM, |width| width.saturating_sub(hanging));

    let (lines, cut) = body_spans(&text.text, room, theme.ellipsis());
    for (line, (start, end)) in lines.into_iter().enumerate() {
        if line == 0 {
            let _ = write!(
                out,
                "{}{marker_style}{marker}{marker_style:#} ",
                " ".repeat(leading),
            );
        } else {
            out.push_str(&" ".repeat(hanging));
        }
        paint(out, text, start, end, viewport);
        if cut {
            push_ellipsis(out, viewport);
        }
        out.push('\n');
    }
}

/// Folds at the terminal's width with no indent, or is cut under [`MIN_FOLD_ROOM`]; without a width,
/// the text is one line.
fn write_line(out: &mut String, text: &Text, viewport: Viewport) {
    let room = viewport.width.unwrap_or(usize::MAX);
    let (lines, cut) = body_spans(&text.text, room, viewport.theme.ellipsis());
    for (start, end) in lines {
        paint(out, text, start, end, viewport);
        if cut {
            push_ellipsis(out, viewport);
        }
        out.push('\n');
    }
}

fn write_message(out: &mut String, tone: Tone, text: &str, hint: Option<&str>, viewport: Viewport) {
    let theme = viewport.theme;
    let style = tone_style(tone, viewport);
    let glyph = tone_glyph(tone, viewport.theme);

    let (lines, cut) = body_spans(
        text,
        body_room(viewport, STATUS_PREFIX_WIDTH),
        theme.ellipsis(),
    );
    for (line, (start, end)) in lines.into_iter().enumerate() {
        if line == 0 {
            let _ = write!(
                out,
                "{GUTTER}{style}{glyph}{style:#}  {}",
                &text[start..end]
            );
        } else {
            let _ = write!(
                out,
                "{}{}",
                " ".repeat(GUTTER.width() + STATUS_PREFIX_WIDTH),
                &text[start..end]
            );
        }
        if cut {
            push_ellipsis(out, viewport);
        }
        out.push('\n');
    }

    // The hint stays on one logical line. The final physical-width pass clips it instead of inserting
    // a line break that would turn one command into two shell lines.
    if let Some(hint) = hint {
        let accent = viewport.style(theme.accent());
        let _ = writeln!(out, "{GUTTER}   {accent}{hint}{accent:#}");
    }
}

/// What was left out, stated plainly.
///
/// A collapsed list that does not state so reads as the complete set, leading
/// a reader to debug the wrong thing.
fn write_hidden(out: &mut String, hidden: usize, noun: &str, viewport: Viewport) {
    let theme = viewport.theme;
    if hidden == 0 {
        return;
    }

    let muted = viewport.style(theme.muted());
    let plural = if hidden == 1 { "" } else { "s" };
    let _ = writeln!(
        out,
        "{GUTTER}{muted}{} {hidden} more {noun}{plural}{muted:#}",
        theme.ellipsis(),
    );
}

fn pad(text: &str, width: usize, align: Align) -> String {
    let padding = " ".repeat(width.saturating_sub(text.width()));

    match align {
        Align::Start => format!("{text}{padding}"),
        Align::End => format!("{padding}{text}"),
    }
}

/// Writes the bytes of `value` from `start` to `end`: plain text in its one style, styled text cut at
/// every part it crosses, each piece in its role's style.
fn paint(out: &mut String, value: &Text, start: usize, end: usize, viewport: Viewport) {
    let parts = value.parts().filter(|parts| !parts.is_empty());
    let Some(parts) = parts else {
        let style = value_style(value, viewport);
        let _ = write!(out, "{style}{}{style:#}", &value.text[start..end]);
        return;
    };

    let mut from = 0;
    for (part, role) in parts {
        let to = from + part.len();
        let (a, b) = (from.max(start), to.min(end));
        if a < b {
            let style = role_style(role, viewport);
            let _ = write!(out, "{style}{}{style:#}", &value.text[a..b]);
        }
        from = to;
    }
}

/// The style a styled part's role is drawn in.
fn role_style(role: Role, viewport: Viewport) -> anstyle::Style {
    let theme = viewport.theme;
    let style = match role {
        Role::Plain => theme.body(),
        // A prompt part reads as the brand accent, as a prompt tone does.
        Role::Accent | Role::Prompt => theme.accent(),
        Role::Muted => theme.muted(),
        Role::Success => theme.success(),
        Role::Info => theme.info(),
        Role::Warn => theme.warn(),
        Role::Error => theme.error(),
        Role::Strong => theme.body().bold(),
    };

    viewport.style(style)
}

fn value_style(value: &Text, viewport: Viewport) -> anstyle::Style {
    if value.muted {
        viewport.style(viewport.theme.muted())
    } else {
        viewport.style(viewport.theme.body())
    }
}

/// The marker glyph for a tone.
///
/// `Muted` borrows the quiet note bullet and `Prompt` is the marker the prompt
/// widgets draw: the two tones the render engine carries beyond the
/// conventional four exist for prompts and incidental detail, so they read as
/// chrome rather than as a fifth and sixth severity.
fn tone_glyph(tone: Tone, theme: Theme) -> &'static str {
    match tone {
        Tone::Success => theme.success_glyph(),
        Tone::Info => theme.info_glyph(),
        Tone::Warn => theme.warn_glyph(),
        Tone::Error => theme.error_glyph(),
        Tone::Muted => theme.info_glyph(),
        Tone::Prompt => theme.prompt_glyph(),
    }
}

fn tone_style(tone: Tone, viewport: Viewport) -> anstyle::Style {
    let theme = viewport.theme;
    let style = match tone {
        Tone::Success => theme.success(),
        Tone::Info => theme.info(),
        Tone::Warn => theme.warn(),
        Tone::Error => theme.error(),
        Tone::Muted => theme.muted(),
        // A prompt marker reads as the brand accent, never one of the reserved four.
        Tone::Prompt => theme.accent(),
    };

    viewport.style(style)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::element::{self, Column};
    use crate::theme::{Brand, Depth, Glyphs, Ground};

    fn fold(value: &str, room: usize) -> Vec<&str> {
        let mut lines = Vec::new();

        walk_fold(value, room, |start, end| lines.push(&value[start..end]));

        lines
    }

    fn plain() -> Viewport {
        Viewport {
            theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
            color: false,
            width: None,
            height: None,
        }
    }

    /// A terminal of a known size. Ambient width would make every layout
    /// assertion depend on the runner's window.
    fn narrow(columns: usize) -> Viewport {
        Viewport {
            theme: plain().theme,
            color: false,
            width: Some(columns),
            height: None,
        }
    }

    fn laid_out_in(elements: &[Element], viewport: Viewport) -> String {
        strip(render(elements, viewport))
    }

    /// Text a developer's own source can produce must not move the cursor.
    ///
    /// A cell carrying a line break occupies two rows while measuring as one,
    /// and every row below it comes out misaligned. Diagnostic messages are
    /// derived from user source, so this is reachable rather than theoretical.
    #[test]
    fn a_cell_carrying_a_line_break_cannot_break_the_table() {
        let rendered = laid_out(&[Element::Table {
            columns: vec![Column::new("what"), Column::new("where")],
            rows: vec![
                vec![Text::new("first\nsecond"), Text::new("a")],
                vec![Text::new("plain"), Text::new("b")],
            ],
            hidden: 0,
        }]);

        // Two rows and a header, not three rows and a header.
        assert_eq!(rendered.lines().count(), 3, "{rendered:?}");
        assert!(rendered.contains("first second"), "{rendered:?}");
    }

    /// An escape sequence in a cell measures as several columns and paints none,
    /// or repaints the line it is on.
    #[test]
    fn a_cell_carrying_an_escape_cannot_repaint_the_line() {
        let rendered = laid_out(&[Element::facts(
            None,
            [("key", Text::new("value\u{1b}[31m"))],
        )]);

        assert!(!rendered.contains('\u{1b}'), "{rendered:?}");
    }

    /// A grid that will not fit turns ninety degrees rather than running past
    /// the edge.
    #[test]
    fn a_table_too_wide_for_its_terminal_becomes_one_record_per_row() {
        let table = Element::Table {
            columns: vec![Column::new("kind"), Column::new("name"), Column::new("at")],
            rows: vec![
                vec![
                    Text::new("class"),
                    Text::new("App\\Domain\\Billing\\InvoiceLineItemRepository"),
                    Text::new("12:1-88:2"),
                ],
                vec![
                    Text::new("class"),
                    Text::new("App\\Domain\\Billing\\CreditNoteRepository"),
                    Text::new("91:1-140:2"),
                ],
            ],
            hidden: 0,
        };

        let rendered = laid_out_in(&[table], narrow(40));
        // What this actually checks: a line that runs past the edge is broken
        // by the terminal, not by the renderer, and `lines()` never sees that
        // break.
        for line in rendered.lines() {
            assert!(
                line.width() <= 40,
                "a {} column line on a 40 column terminal: {line:?}",
                line.width(),
            );
        }

        assert!(rendered.contains("kind"), "{rendered}");
        assert!(rendered.contains("at"), "{rendered}");
        // Broken across lines, never shortened.
        let joined: String = rendered.lines().map(str::trim).collect::<Vec<_>>().join("");

        assert!(
            joined.contains("App\\Domain\\Billing\\InvoiceLineItemRepository"),
            "a value was lost: {rendered}",
        );
        assert!(
            rendered.contains("91:1-140:2"),
            "a field was dropped: {rendered}"
        );
    }

    /// A row that carries fewer cells than the table has columns still shows the
    /// column. Otherwise a reader cannot tell a value that is missing from a
    /// column that is.
    #[test]
    fn a_short_row_still_shows_every_column() {
        let rendered = laid_out_in(
            &[Element::Table {
                columns: vec![Column::new("kind"), Column::new("name"), Column::new("at")],
                rows: vec![vec![Text::new("class"), Text::new("Demo")]],
                hidden: 0,
            }],
            narrow(30),
        );

        assert!(rendered.contains("at"), "a column vanished: {rendered}");
    }

    /// Facts overflow the way a stacked row does, and are far more common; a
    /// project path in a heading block reaches this first.
    #[test]
    fn a_long_fact_is_broken_under_its_own_label() {
        let rendered = laid_out_in(
            &[Element::facts(
                None,
                [("root", Text::new("/workspace/src/Domain/Invoices"))],
            )],
            narrow(30),
        );

        for line in rendered.lines() {
            assert!(line.width() <= 30, "{line:?}");
        }

        // The continuation sits under the value, not under the label.
        let lines: Vec<&str> = rendered.lines().collect();
        assert!(lines.len() > 1, "{rendered}");
        assert!(lines[1].starts_with("        "), "{rendered}");
    }

    /// A crash, not a layout fault.
    ///
    /// When the character that overflows is itself the space, it was both the
    /// break candidate and the character being placed: the cut landed on it and
    /// the line restarted after it, so the width recount needed a range
    /// starting one byte past its own end.
    #[test]
    fn a_space_landing_exactly_on_the_edge_does_not_panic() {
        let value = "no composer.json in /workspace; \
                     init adopts an existing Composer project";

        // Every width, because which character lands on the edge determines
        // whether the bug fires.
        for room in 1..=value.width() {
            let folded = fold(value, room);

            assert!(folded.iter().all(|line| line.width() <= room), "{room}");
        }
    }

    /// Nothing is lost to a break, whichever kind of break it was.
    #[test]
    fn folding_keeps_every_word() {
        let value = "alpha bravo charlie delta echo foxtrot";

        for room in 4..=value.width() {
            let folded = fold(value, room);

            assert_eq!(
                folded.concat().replace(' ', ""),
                value.replace(' ', ""),
                "{room}",
            );
        }
    }

    #[test]
    fn folding_preserves_non_breaking_space_at_a_forced_break() {
        let folded = fold("a\u{a0}b", 2);

        assert_eq!(folded, vec!["a\u{a0}", "b"]);
    }

    #[test]
    fn status_folding_preserves_non_breaking_space_at_a_forced_break() {
        let rendered = laid_out_in(&[Element::status(Tone::Info, "a\u{a0}b")], narrow(8));

        assert!(rendered.contains("a\u{a0}"), "{rendered:?}");
    }

    /// A word with nowhere to break still has to fit. Paths and namespaced names
    /// have no spaces at all.
    #[test]
    fn a_value_with_no_spaces_is_still_broken_to_fit() {
        let folded = fold("aaaaaaaaaaaaaaaaaaaaaaaaa", 10);

        assert!(folded.len() > 1);
        assert!(folded.iter().all(|line| line.width() <= 10), "{folded:?}");
        assert_eq!(folded.concat(), "aaaaaaaaaaaaaaaaaaaaaaaaa");
    }

    #[test]
    fn folding_keeps_grapheme_clusters_together() {
        let value = "alpha e\u{301} 👩‍💻 👍🏽 🇺🇸 #️⃣ omega";

        for room in 1..=value.width() {
            let folded = fold(value, room);

            assert_eq!(
                folded.concat().replace(' ', ""),
                value.replace(' ', ""),
                "{room}: {folded:?}",
            );
            assert!(
                folded
                    .iter()
                    .all(|line| { line.width() <= room || line.graphemes(true).count() == 1 }),
                "{room}: {folded:?}",
            );

            for cluster in ["e\u{301}", "👩‍💻", "👍🏽", "🇺🇸", "#️⃣"] {
                assert_eq!(
                    folded.iter().filter(|line| line.contains(cluster)).count(),
                    1,
                    "{room}: {cluster:?} was split in {folded:?}",
                );
            }
        }
    }

    #[test]
    fn an_oversized_grapheme_stays_atomic_without_empty_lines() {
        let folded = fold("x👩‍💻y", 1);

        assert!(folded.iter().all(|line| !line.is_empty()), "{folded:?}");
        assert_eq!(folded.concat(), "x👩‍💻y");
        assert!(folded.contains(&"👩‍💻"), "{folded:?}");
    }

    #[test]
    fn a_colored_status_folds_before_applying_detail_style() {
        let elements = [Element::status(Tone::Success, "finished 👩‍💻 e\u{301}")
            .with_detail("detail with 👍🏽 and 🇺🇸")];
        let colored = render(
            &elements,
            Viewport {
                theme: plain().theme,
                color: true,
                width: Some(24),
                height: None,
            },
        );
        let plain = render(
            &elements,
            Viewport {
                theme: plain().theme,
                color: false,
                width: Some(24),
                height: None,
            },
        );
        let stripped = strip(colored.clone());

        assert_eq!(stripped, plain);
        assert!(colored.contains('\u{1b}'), "{colored:?}");
        assert!(
            stripped.lines().all(|line| line.width() <= 24),
            "{stripped:?}"
        );
        assert!(stripped.contains("👩‍💻"), "{stripped:?}");
        assert!(stripped.contains("e\u{301}"), "{stripped:?}");
        assert!(stripped.contains("👍🏽"), "{stripped:?}");
        assert!(stripped.contains("🇺🇸"), "{stripped:?}");
    }

    /// A hint is one command line even when the terminal is too narrow to show all of it.
    #[test]
    fn a_hint_is_clipped_without_becoming_two_lines() {
        let hint = "ripht build --from-source --with-a-very-long-flag=value";
        let rendered = laid_out_in(
            &[Element::message(Tone::Error, "no runtime").with_hint(hint)],
            narrow(20),
        );

        assert_eq!(rendered.lines().count(), 2, "{rendered}");
        assert!(
            rendered.lines().all(|line| line.width() <= 20),
            "{rendered}"
        );
        assert!(rendered.contains("ripht build ..."), "{rendered}");
    }

    /// No measurement means no narrowing: a pipe or a file gets the unnarrowed
    /// grid.
    #[test]
    fn an_unmeasured_destination_still_gets_a_grid() {
        let table = Element::Table {
            columns: vec![Column::new("kind"), Column::new("name")],
            rows: vec![vec![
                Text::new("class"),
                Text::new("App\\Domain\\Billing\\InvoiceLineItemRepository"),
            ]],
            hidden: 0,
        };

        let rendered = laid_out(&[table]);
        let lines: Vec<&str> = rendered.lines().collect();

        // A header and one row, which is a grid.
        assert_eq!(lines.len(), 2, "{rendered}");
        assert!(lines[0].starts_with("  kind"), "{rendered}");
    }

    /// Rows held back are still reported once the table has turned.
    #[test]
    fn a_stacked_table_still_says_what_it_held_back() {
        let table = Element::Table {
            columns: vec![Column::new("kind"), Column::new("name")],
            rows: vec![vec![
                Text::new("class"),
                Text::new("App\\Domain\\Billing\\InvoiceLineItemRepository"),
            ]],
            hidden: 4,
        };

        assert!(
            laid_out_in(&[table], narrow(30)).contains("4 more rows"),
            "the held-back count vanished when the table turned",
        );
    }

    /// Layout, with the styling taken back off.
    ///
    /// The renderer always styles; the stream strips it when the destination
    /// will not take it. A test about alignment has to strip styling the same
    /// way, or it ends up testing color instead.
    fn laid_out(elements: &[Element]) -> String {
        laid_out_in(elements, plain())
    }

    fn strip(rendered: String) -> String {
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
    fn facts_line_their_values_up() {
        let rendered = laid_out(&[Element::facts(
            None,
            [("version", "0.3.0"), ("php", "8.5.0")],
        )]);

        let lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(lines[0], "  version  0.3.0");
        assert_eq!(lines[1], "  php      8.5.0");
    }

    #[test]
    fn a_table_lines_its_columns_up_and_can_align_right() {
        let rendered = laid_out(&[Element::Table {
            columns: vec![Column::new("name"), Column::aligned_end("size")],
            rows: vec![
                vec![Text::new("igbinary"), Text::new("12")],
                vec![Text::new("pdo"), Text::new("4")],
            ],
            hidden: 0,
        }]);

        let lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(lines[0], "  name      size");
        assert_eq!(lines[1], "  igbinary    12");
        assert_eq!(lines[2], "  pdo          4");
    }

    #[test]
    fn a_collapsed_list_says_what_it_left_out() {
        let rendered = render(
            &[Element::Listing {
                title: None,
                items: vec![Text::new("src")],
                hidden: 3,
            }],
            plain(),
        );

        assert!(rendered.contains("3 more items"), "{rendered}");
    }

    #[test]
    fn one_hidden_row_is_not_pluralized() {
        let rendered = laid_out(&[Element::Listing {
            title: None,
            items: vec![Text::new("src")],
            hidden: 1,
        }]);

        assert!(rendered.contains("1 more item\n"), "{rendered}");
    }

    #[test]
    fn a_child_line_is_indented_without_a_rule_glyph() {
        let rendered = laid_out(&[Element::child("Cannot call method update() on User|null.")]);

        assert!(
            rendered.contains("    `- Cannot call method update() on User|null.\n"),
            "{rendered}",
        );
        assert!(!rendered.contains("│"), "{rendered}");
    }

    #[test]
    fn a_diagnostic_reads_as_one_metadata_and_message_record() {
        let rendered = laid_out(&[
            Element::Status {
                tone: Tone::Error,
                emphasis: StatusEmphasis::Subject,
                subject: "app/Http/ProfileController.php:72:1".to_string(),
                detail: Some("method.nonObject".to_string()),
            },
            Element::child("Cannot call method delete() on App\\Models\\User|null."),
        ]);

        assert_eq!(
            rendered,
            "  x  app/Http/ProfileController.php:72:1  method.nonObject\n    `- Cannot call method delete() on App\\Models\\User|null.\n",
        );
    }

    #[test]
    fn a_diagnostic_colors_only_its_location_with_the_error_tone() {
        let elements = [Element::Status {
            tone: Tone::Error,
            emphasis: StatusEmphasis::Subject,
            subject: "app/Http/ProfileController.php:72:1".to_string(),
            detail: Some("method.nonObject".to_string()),
        }];
        let viewport = Viewport {
            theme: plain().theme,
            color: true,
            width: None,
            height: None,
        };
        let rendered = render(&elements, viewport);
        let error = viewport.style(viewport.theme.error());
        let muted = viewport.style(viewport.theme.muted());

        assert!(
            rendered.contains(&format!(
                "{error}app/Http/ProfileController.php:72:1{error:#}  {muted}method.nonObject{muted:#}",
            )),
            "{rendered:?}",
        );
    }

    #[test]
    fn a_rule_is_a_short_chevron_separator() {
        let rendered = laid_out(&[Element::rule()]);

        assert_eq!(rendered, "  > -----\n");
    }

    #[test]
    fn a_rule_shrinks_with_a_narrow_terminal() {
        let rendered = laid_out_in(&[Element::rule()], narrow(6));

        assert_eq!(rendered, "  > --\n");
    }

    #[test]
    fn a_diagnostic_rule_has_one_empty_line_on_each_side() {
        let rendered = laid_out(&[Element::status_rule(Tone::Error, "5 error(s)")]);

        assert_eq!(rendered, "\n  > -----  5 error(s)\n\n");
    }

    #[test]
    fn a_diagnostic_rule_colors_the_verdict_without_a_second_error_glyph() {
        let elements = [Element::status_rule(Tone::Error, "5 error(s)")];
        let viewport = Viewport {
            theme: plain().theme,
            color: true,
            width: None,
            height: None,
        };
        let rendered = render(&elements, viewport);
        let error = viewport.style(viewport.theme.error());

        assert!(
            rendered.contains(&format!("{error}5 error(s){error:#}")),
            "{rendered:?}",
        );
        assert_eq!(strip(rendered), "\n  > -----  5 error(s)\n\n");
    }

    #[test]
    fn a_child_line_keeps_its_hanging_indent_when_folded() {
        let rendered = laid_out_in(
            &[Element::child(
                "Template type T of method App\\Http\\Controllers\\Settings\\ProfileController::edit() is not referenced in a parameter.",
            )],
            narrow(64),
        );
        let lines = rendered.lines().collect::<Vec<_>>();

        assert_eq!(
            lines,
            vec![
                "    `- Template type T of method",
                "       App\\Http\\Controllers\\Settings\\ProfileController::edit()",
                "       is not referenced in a parameter.",
            ],
        );
    }

    #[test]
    fn a_message_can_carry_the_command_that_fixes_it() {
        let rendered = render(
            &[Element::message(Tone::Error, "no runtime found")
                .with_hint("ripht build --from-source")],
            plain(),
        );

        assert!(rendered.contains("no runtime found"), "{rendered}");
        assert!(rendered.contains("ripht build --from-source"), "{rendered}");
    }

    #[test]
    fn a_folded_message_lines_up_with_its_first_line() {
        let message = Element::message(Tone::Info, "alpha bravo charlie").with_hint("ripht doctor");

        assert_eq!(
            laid_out_in(&[message], narrow(18)),
            "  -  alpha bravo\n     charlie\n     ripht doctor\n"
        );
    }

    /// The two tones the engine carries beyond the conventional four still
    /// render: a muted status reads as a quiet note, a prompt status and a
    /// prompt message start with the brand's prompt marker.
    #[test]
    fn the_muted_and_prompt_tones_render_as_chrome() {
        let brand = Brand {
            prompt: ("?", "?"),
            ..Brand::default()
        };
        let viewport = Viewport {
            theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, brand),
            ..plain()
        };

        let rendered = laid_out_in(
            &[
                Element::status(Tone::Muted, "skipped"),
                Element::status(Tone::Prompt, "pick one"),
                Element::message(Tone::Prompt, "or none"),
            ],
            viewport,
        );

        assert_eq!(rendered, "  -  skipped\n  ?  pick one\n  ?  or none\n");
    }

    /// Layout must not assume one byte is one column, or a table containing a
    /// non-Latin name comes out ragged.
    #[test]
    fn column_widths_are_measured_in_display_columns() {
        let rendered = laid_out(&[Element::facts(None, [("名前", "a"), ("x", "b")])]);

        let lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(lines[0], "  名前  a");
        assert_eq!(lines[1], "  x     b");
    }

    fn items(count: usize) -> Vec<String> {
        (0..count).map(|index| format!("item-{index}")).collect()
    }

    fn choices(count: usize, active: usize) -> Element {
        Element::ChoiceList {
            label: "Pick".to_string(),
            items: items(count),
            active,
            filter: None,
        }
    }

    fn fitted(elements: &[Element], height: usize) -> String {
        render(elements, plain().with_height(Some(height)))
    }

    fn line_count(rendered: &str) -> usize {
        rendered.lines().count()
    }

    #[test]
    fn a_list_taller_than_the_height_is_windowed_around_the_active_item() {
        let rendered = fitted(&[choices(200, 150)], 23);

        assert_eq!(line_count(&rendered), 23, "{rendered}");
        assert!(
            rendered.contains("> item-150\n"),
            "the active item stays visible: {rendered}"
        );
        assert!(
            rendered.contains("^ "),
            "an indicator counts the items above: {rendered}"
        );
        assert!(
            rendered.contains("v "),
            "an indicator counts the items below: {rendered}"
        );
        assert!(!rendered.contains("item-0\n"), "{rendered}");
    }

    #[test]
    fn the_window_counts_what_it_hides() {
        let rendered = fitted(&[choices(200, 150)], 23);
        let shown = rendered.matches("item-").count();
        let above: usize = count_after(&rendered, "^ ");
        let below: usize = count_after(&rendered, "v ");

        assert_eq!(above + shown + below, 200, "{rendered}");
    }

    fn count_after(rendered: &str, marker: &str) -> usize {
        rendered
            .lines()
            .find_map(|line| line.trim_start().strip_prefix(marker))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|number| number.parse().ok())
            .unwrap_or(0)
    }

    #[test]
    fn a_window_at_either_end_shows_that_end_and_one_indicator() {
        let top = fitted(&[choices(200, 0)], 23);
        assert_eq!(line_count(&top), 23, "{top}");
        assert!(top.contains("> item-0\n") && !top.contains("^ "), "{top}");

        let bottom = fitted(&[choices(200, 199)], 23);
        assert_eq!(line_count(&bottom), 23, "{bottom}");
        assert!(
            bottom.contains("> item-199\n") && !bottom.contains("v "),
            "{bottom}"
        );
    }

    #[test]
    fn a_frame_that_fits_or_has_no_height_is_drawn_whole() {
        let small = [choices(10, 3)];
        assert_eq!(fitted(&small, 23), render(&small, plain()));

        let tall = [choices(200, 150)];
        assert_eq!(line_count(&render(&tall, plain())), 201);
    }

    #[test]
    fn two_lists_share_the_height_and_both_keep_their_active_item() {
        let rendered = fitted(&[choices(100, 10), choices(100, 90)], 23);

        assert!(line_count(&rendered) <= 23, "{rendered}");
        assert_eq!(
            rendered.matches("Pick").count(),
            2,
            "both headers: {rendered}"
        );
        assert!(
            rendered.contains("> item-10\n") && rendered.contains("> item-90\n"),
            "{rendered}"
        );
    }

    #[test]
    fn multi_choice_lists_and_trees_window_too() {
        let multi = Element::MultiChoiceList {
            label: "Features".to_string(),
            items: items(100),
            active: 60,
            selected: vec![60],
        };
        let rendered = fitted(&[multi], 10);
        assert!(line_count(&rendered) <= 10, "{rendered}");
        assert!(rendered.contains("item-60"), "{rendered}");

        let tree = Element::Tree {
            nodes: (0..100)
                .map(|index| element::TreeNode {
                    label: format!("node-{index}"),
                    depth: 0,
                    expandable: false,
                    expanded: false,
                })
                .collect(),
            cursor: 50,
        };
        let rendered = fitted(&[tree], 10);
        assert!(line_count(&rendered) <= 10, "{rendered}");
        assert!(rendered.contains("node-50"), "{rendered}");
    }

    #[test]
    fn content_past_the_height_is_clipped_and_says_so() {
        let messages: Vec<Element> = (0..30)
            .map(|index| Element::message(Tone::Info, format!("line-{index}")))
            .collect();
        let rendered = fitted(&messages, 10);

        assert_eq!(line_count(&rendered), 10, "{rendered}");
        assert!(
            rendered.contains("line-0"),
            "the top of the frame is kept: {rendered}"
        );
        assert!(
            rendered.lines().last().unwrap().contains("more lines"),
            "{rendered}"
        );
    }

    #[test]
    fn a_tiny_height_still_shows_the_active_item() {
        let rendered = fitted(&[choices(200, 120)], 3);

        assert!(line_count(&rendered) <= 3, "{rendered}");
        assert!(rendered.contains("item-120"), "{rendered}");
    }

    #[test]
    fn items_that_break_lines_still_fit_the_height() {
        let tall = Element::ChoiceList {
            label: "Pick".to_string(),
            items: (0..40)
                .map(|index| format!("item-{index}\nsecond line"))
                .collect(),
            active: 20,
            filter: None,
        };
        let rendered = fitted(&[tall], 12);

        assert!(line_count(&rendered) <= 12, "{rendered}");
    }

    fn colored(width: Option<usize>) -> Viewport {
        Viewport {
            theme: plain().theme,
            color: true,
            width,
            height: None,
        }
    }

    fn desk() -> Text {
        Text::styled([
            ("desk", Role::Accent),
            (" 3 open", Role::Muted),
            (" !", Role::Strong),
        ])
    }

    #[test]
    fn a_one_line_cut_of_a_styled_line_ends_its_style_before_the_ellipsis() {
        let viewport = colored(Some(12)).with_height(Some(1));
        let long = Text::styled([
            ("desk", Role::Accent),
            (" 3 open alerts and a long tail", Role::Muted),
        ]);

        let rendered = render(&[Element::line(long)], viewport);

        assert_eq!(rendered.matches('\n').count(), 1, "{rendered:?}");
        assert!(
            crate::layout::visible_width(rendered.trim_end()) <= 12,
            "{rendered:?}"
        );
        assert!(strip(rendered.clone()).starts_with("desk"), "{rendered:?}");
        assert!(
            strip(rendered.clone()).trim_end().ends_with("..."),
            "{rendered:?}"
        );
        assert!(rendered.contains("\u{1b}[0m"), "{rendered:?}");
    }

    #[test]
    fn styled_text_paints_each_part_in_its_role() {
        let viewport = colored(None);
        let rendered = render(&[Element::child(desk())], viewport);
        let accent = role_style(Role::Accent, viewport);
        let muted = role_style(Role::Muted, viewport);
        let strong = role_style(Role::Strong, viewport);

        assert!(
            rendered.contains(&format!("{accent}desk{accent:#}")),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&format!("{muted} 3 open{muted:#}")),
            "{rendered:?}"
        );
        assert!(
            rendered.contains(&format!("{strong} !{strong:#}")),
            "{rendered:?}"
        );
    }

    #[test]
    fn a_line_starts_at_the_left_edge_with_no_glyph() {
        let rendered = laid_out(&[Element::line("q quit  a acknowledge")]);

        assert!(
            rendered.lines().any(|line| line == "q quit  a acknowledge"),
            "{rendered}"
        );
        assert!(!rendered.contains('`'), "{rendered}");
    }

    #[test]
    fn a_line_without_a_width_is_one_line() {
        let long = "x".repeat(120);
        let rendered = laid_out(&[Element::line(long.as_str())]);

        assert_eq!(
            rendered
                .lines()
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>(),
            [long.as_str()],
        );
    }

    #[test]
    fn a_long_line_folds_with_no_hanging_indent() {
        let rendered = laid_out_in(
            &[Element::line("alpha beta gamma delta epsilon")],
            narrow(12),
        );
        let lines: Vec<&str> = rendered.lines().filter(|line| !line.is_empty()).collect();

        assert!(lines.len() >= 3, "{rendered}");
        assert!(
            lines
                .iter()
                .all(|line| !line.starts_with(' ') && line.width() <= 12),
            "{rendered}"
        );
        assert_eq!(
            lines.join(" ").split_whitespace().collect::<Vec<_>>(),
            ["alpha", "beta", "gamma", "delta", "epsilon"],
        );
    }

    #[test]
    fn a_styled_line_paints_each_part_in_its_role() {
        let viewport = colored(None);
        let rendered = render(&[Element::line(desk())], viewport);
        let accent = role_style(Role::Accent, viewport);
        let muted = role_style(Role::Muted, viewport);

        assert!(
            rendered.starts_with(&format!("{accent}desk{accent:#}{muted} 3 open{muted:#}")),
            "{rendered:?}"
        );
    }

    #[test]
    fn styled_text_lays_out_exactly_like_its_plain_text() {
        let long = Text::styled([
            ("the accent part runs long ", Role::Accent),
            ("and the muted part keeps going past the edge", Role::Muted),
        ]);
        let plain_text = Text::new(long.text.clone());
        for element in [
            |t: Text| Element::child(t),
            |t: Text| Element::listing(None, [t]),
            |t: Text| Element::Facts {
                title: None,
                rows: vec![("key".to_string(), t)],
            },
        ] {
            let styled = render(&[element(long.clone())], colored(Some(30)));
            let unstyled = render(&[element(plain_text.clone())], narrow(30));

            assert_eq!(
                strip(styled),
                unstyled,
                "a fold across a part boundary keeps the plain layout"
            );
        }
    }

    #[test]
    fn styled_table_cells_keep_their_alignment() {
        let elements = [Element::Table {
            columns: vec![Column::new("name"), Column::aligned_end("count")],
            rows: vec![
                vec![
                    Text::styled([("a", Role::Accent)]),
                    Text::styled([("7", Role::Success)]),
                ],
                vec![Text::new("longer"), Text::new("123")],
            ],
            hidden: 0,
        }];
        let styled = strip(render(&elements, colored(None)));
        let plain_rows = render(
            &[Element::Table {
                columns: vec![Column::new("name"), Column::aligned_end("count")],
                rows: vec![
                    vec![Text::new("a"), Text::new("7")],
                    vec![Text::new("longer"), Text::new("123")],
                ],
                hidden: 0,
            }],
            plain(),
        );

        assert_eq!(styled, plain_rows);
    }

    #[test]
    fn styled_text_without_color_is_its_plain_text() {
        assert_eq!(
            render(&[Element::child(desk())], plain()),
            render(&[Element::child(Text::new("desk 3 open !"))], plain()),
        );
    }

    #[test]
    fn flattening_a_styled_part_keeps_every_part_whole() {
        // U+0085 is a two-byte control character that flattens to one byte.
        let text = Text::styled([("a\u{85}b", Role::Accent), ("tail", Role::Muted)]);
        let parts = text.parts().expect("whole parts");

        assert_eq!(parts, vec![("a?b", Role::Accent), ("tail", Role::Muted)]);
    }

    #[test]
    fn spans_that_do_not_cut_whole_parts_draw_as_plain_text() {
        let broken = Text {
            text: "héllo".to_string(),
            muted: false,
            spans: vec![element::Span {
                end: 2,
                role: Role::Accent,
            }],
        };
        let rendered = render(&[Element::child(broken)], colored(None));

        assert!(strip(rendered).contains("héllo"));
    }

    /// The non-blank lines of `element` drawn `width` columns wide, with no color.
    fn drawn_lines(element: Element, width: usize) -> Vec<String> {
        render(&[element], narrow(width))
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Each element below leaves its body six columns of room: fewer than the eight a fold needs, so
    /// the body is cut to one line ending in the ellipsis instead of stacking a few letters per line.
    #[test]
    fn a_body_with_fewer_than_eight_columns_is_cut_to_one_line() {
        let long = "acknowledged by the operator";
        let cases = [
            ("line", Element::line(long), 6),
            ("listing item", Element::listing(None, [long]), 10),
            ("child", Element::child(long), 13),
            ("facts value", Element::facts(None, [("k", long)]), 11),
            ("status", Element::status(Tone::Warn, long), 11),
            ("rule status", Element::status_rule(Tone::Warn, long), 17),
            ("message", Element::message(Tone::Info, long), 11),
        ];

        for (name, element, width) in cases {
            let lines = drawn_lines(element, width);

            assert_eq!(lines.len(), 1, "{name}: {lines:?}");
            assert!(lines[0].ends_with("ack..."), "{name}: {lines:?}");
            assert!(lines[0].width() <= width, "{name}: {lines:?}");
        }
    }

    #[test]
    fn a_narrow_listing_draws_one_line_per_item() {
        let items = ["first item to do", "second item to do", "third item to do"];
        let lines = drawn_lines(Element::listing(None, items), 10);

        assert_eq!(lines.len(), 3, "{lines:?}");
        for (line, item) in lines.iter().zip(items) {
            assert!(line.ends_with(&format!("{}...", &item[..3])), "{lines:?}");
        }
    }

    #[test]
    fn a_body_with_seven_columns_is_cut() {
        let lines = drawn_lines(Element::line("acknowledged by the operator"), 7);

        assert_eq!(lines, ["ackn..."]);
    }

    #[test]
    fn a_body_with_eight_columns_still_folds() {
        let lines = drawn_lines(Element::line("acknowledged by the operator"), 8);

        assert!(lines.len() > 1, "{lines:?}");
        assert!(lines.iter().all(|line| !line.ends_with("...")), "{lines:?}");
    }

    #[test]
    fn a_cut_too_narrow_for_its_ellipsis_keeps_what_fits() {
        let lines = drawn_lines(Element::line("acknowledged"), 2);

        assert_eq!(lines, ["ac"]);
    }

    #[test]
    fn a_cut_starts_after_leading_spaces_and_skips_a_blank_body() {
        assert_eq!(drawn_lines(Element::line("      leading"), 6), ["lea..."]);
        assert_eq!(render(&[Element::line("            ")], narrow(6)), "");
    }

    #[test]
    fn a_body_with_no_room_keeps_only_its_marker() {
        let lines = drawn_lines(Element::listing(None, ["acknowledged"]), 4);

        assert_eq!(lines, ["  | "]);
    }

    #[test]
    fn a_cut_never_splits_a_wide_character_and_uses_the_unicode_ellipsis() {
        let viewport = Viewport {
            theme: Theme::new(
                Depth::Basic,
                Glyphs::Unicode,
                Ground::Dark,
                Brand::default(),
            ),
            ..narrow(5)
        };

        assert_eq!(
            render(&[Element::line("abc漢字漢字")], viewport),
            "abc\u{2026}\n"
        );
    }

    #[test]
    fn a_cut_styled_body_keeps_its_parts_styled_and_mutes_the_ellipsis() {
        let viewport = Viewport {
            color: true,
            ..narrow(6)
        };
        let text = Text::styled([("ack", Role::Accent), ("nowledged", Role::Plain)]);
        let rendered = render(&[Element::line(text)], viewport);
        let muted = viewport.style(viewport.theme.muted());

        assert_eq!(strip(rendered.clone()), "ack...\n");
        assert!(
            rendered.contains(&format!("{muted}...{muted:#}")),
            "{rendered:?}"
        );
    }

    #[test]
    fn render_boundary_normalizes_direct_and_nested_element_literals() {
        let rendered = render(
            &[Element::Layout {
                direction: element::Direction::Column,
                gap: 0,
                children: vec![(
                    element::Size::Fit,
                    Element::Message {
                        tone: Tone::Info,
                        text: "first\nsecond\u{1b}[31m".to_owned(),
                        hint: Some("run\tthis".to_owned()),
                    },
                )],
            }],
            narrow(80),
        );

        assert!(!rendered.contains('\u{1b}'), "{rendered:?}");
        assert!(rendered.contains("first second?[31m"), "{rendered:?}");
        assert!(rendered.contains("run this"), "{rendered:?}");
    }

    #[test]
    fn direct_layout_nesting_uses_the_wire_limit_and_draws_a_diagnostic_one_over() {
        use crate::element::{Direction, MAX_LAYOUT_DEPTH, Size};

        let nested = |depth| {
            let mut element = Element::line("leaf");
            for _ in 0..depth {
                element = Element::Layout {
                    direction: Direction::Column,
                    gap: 0,
                    children: vec![(Size::Fit, element)],
                };
            }

            element
        };

        let accepted = render(&[nested(MAX_LAYOUT_DEPTH)], narrow(80));
        assert!(accepted.contains("leaf"), "{accepted:?}");

        let refused = render(&[nested(MAX_LAYOUT_DEPTH + 1)], narrow(80));
        assert!(
            refused.contains("render layouts nest deeper than 16"),
            "{refused:?}"
        );
        assert!(!refused.contains("leaf"), "{refused:?}");
    }

    #[test]
    fn every_render_path_respects_the_final_physical_width() {
        use crate::element::{Direction, RuleStatus, Size, StatusEmphasis, TreeNode};

        let elements = vec![
            Element::title("a title"),
            Element::facts(Some("facts"), [("key", Text::new("value"))]),
            Element::Table {
                columns: vec![Column::new("column")],
                rows: vec![vec![Text::new("cell")]],
                hidden: 0,
            },
            Element::Status {
                tone: Tone::Success,
                emphasis: StatusEmphasis::Subject,
                subject: "subject".into(),
                detail: Some("detail".into()),
            },
            Element::listing(Some("items"), ["one", "two"]),
            Element::Child {
                text: Text::new("child"),
            },
            Element::line(Text::styled([("styled", Role::Accent)])),
            Element::Rule {
                status: Some(RuleStatus {
                    tone: Tone::Warn,
                    subject: "rule".into(),
                    detail: Some("detail".into()),
                }),
            },
            Element::message(Tone::Error, "message").with_hint("a very long copyable command"),
            Element::spinner("waiting", 2),
            Element::progress("working", 0.5),
            Element::input("name", "value", 2),
            Element::confirm("continue", true),
            Element::choice_list("pick", ["one".into(), "two".into()], 0, None),
            Element::MultiChoiceList {
                label: "pick".into(),
                items: vec!["one".into(), "two".into()],
                active: 1,
                selected: vec![0],
            },
            Element::NumberField {
                label: "count".into(),
                value: "5".into(),
                min: Some(0.0),
                max: Some(10.0),
                step: Some(1.0),
            },
            Element::PathField {
                label: "file".into(),
                value: "src/".into(),
                cursor: 4,
                completions: vec!["src/lib.rs".into()],
            },
            Element::Tree {
                nodes: vec![TreeNode {
                    label: "leaf".into(),
                    depth: usize::MAX,
                    expandable: false,
                    expanded: false,
                }],
                cursor: 0,
            },
            Element::Layout {
                direction: Direction::Row,
                gap: usize::MAX,
                children: vec![
                    (Size::Grow(1), Element::line("left")),
                    (Size::Grow(1), Element::line("right")),
                ],
            },
        ];

        for width in [0, 1, 5, 80] {
            let viewport = Viewport {
                color: true,
                ..narrow(width)
            };
            let rendered = render(&elements, viewport);
            assert!(
                rendered
                    .lines()
                    .all(|line| layout::visible_width(line) <= width),
                "width {width}: {rendered:?}"
            );
        }
    }
}
