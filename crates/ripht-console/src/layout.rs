//! Flexbox row and column layout renderer powered by `taffy`.
//!
//! Each [`Element::Layout`](crate::element::Element::Layout) places its
//! children side by side (`Direction::Row`) or stacked (`Direction::Column`),
//! allocating display columns and lines according to each child's
//! [`Size`](crate::element::Size):
//!
//! ```text
//! render(direction, gap, children, viewport)
//! -> taffy: one flex container, one leaf per child      Grow  -> proportional share
//!                                                       Fixed -> exact columns/lines
//!                                                       Fit   -> measured content size
//!    leaf measure: render the child at the offered width and count its lines
//! -> draw each child into its solved box                lists window, text folds, overflow clips
//! -> Row joins boxes line by line with `gap` spaces     each slice clipped or padded to box width
//!    Column stacks boxes with `gap` blank lines
//! ```
//!
//! Every child — including a nested layout — is measured as a single leaf by
//! rendering it and caching the rendered output in [`Measured`]. That avoids
//! re-rendering the same child across multiple `taffy` measurement passes and
//! lets the final paint reuse any drawing that already fits its box. A nested
//! layout keeps its own [`Measured`] inside its parent's, so drawing it at a
//! second width reuses what its children drew at the first.

use std::borrow::Cow;
use std::collections::HashMap;

use taffy::prelude::{
    AvailableSpace, Display, FlexDirection, Size as Extent, Style, TaffyTree, auto, length, zero,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::element::{Direction, Element, MAX_GAP, Size};
use crate::human;
use crate::terminal::Viewport;

/// The width a layout is drawn at when the destination is not a terminal and reports none.
const UNMEASURED_WIDTH: usize = 100;

/// Draws a layout's children into `out`, sized to `viewport`.
pub(crate) fn render(
    out: &mut String,
    direction: Direction,
    gap: usize,
    children: &[(Size, Element)],
    viewport: Viewport,
) {
    let gap = gap.min(MAX_GAP);
    render_measured(
        out,
        direction,
        gap,
        children,
        viewport,
        &mut Measured::default(),
    );
}

/// [`render`], reusing the drawings already made of these children at this viewport's width.
pub(crate) fn render_measured(
    out: &mut String,
    direction: Direction,
    gap: usize,
    children: &[(Size, Element)],
    viewport: Viewport,
    measured: &mut Measured,
) {
    if children.is_empty() {
        return;
    }

    let gap = gap.min(MAX_GAP);
    let width = viewport.width.unwrap_or(UNMEASURED_WIDTH);
    let boxes = boxes(direction, gap, children, width, viewport, measured);
    let cells: Vec<Cow<'_, str>> = children
        .iter()
        .zip(&boxes)
        .enumerate()
        .map(|(index, ((_, child), &(w, h)))| cell(measured, index, child, w, h, viewport))
        .collect();

    match direction {
        Direction::Row => {
            let split: Vec<Vec<&str>> = cells
                .iter()
                .zip(&boxes)
                .map(|(cell, &(_, h))| cell.lines().take(h).collect())
                .collect();
            let tallest = split.iter().map(Vec::len).max().unwrap_or(0);
            let last = split.len() - 1;
            for line in 0..tallest {
                let start = out.len();
                for (index, (cell, &(w, _))) in split.iter().zip(&boxes).enumerate() {
                    push_fitted(out, cell.get(line).copied().unwrap_or(""), w);
                    if index != last {
                        out.extend(std::iter::repeat_n(' ', gap));
                    }
                }
                end_line(out, start);
            }
        }
        Direction::Column => {
            // Every box keeps its full height, so a short child leaves blank lines rather than pulling
            // the children below it up.
            for (index, (cell, &(w, h))) in cells.iter().zip(&boxes).enumerate() {
                if index != 0 {
                    out.extend(std::iter::repeat_n('\n', gap));
                }
                let mut lines = cell.lines();
                for _ in 0..h {
                    let start = out.len();
                    push_fitted(out, lines.next().unwrap_or(""), w);
                    end_line(out, start);
                }
            }
        }
    }
}

/// Each child's box, `(columns, lines)`, in child order.
///
/// A row's children share its width; a column's share its height when the viewport has one and a
/// child grows, and otherwise take the lines their content needs. The solver runs on whole cells, and
/// a failure (which taffy reports only for a node it was never given) falls back to an even split.
/// Boxes already solved at this width and height are reused.
fn boxes(
    direction: Direction,
    gap: usize,
    children: &[(Size, Element)],
    width: usize,
    viewport: Viewport,
    measured: &mut Measured,
) -> Vec<(usize, usize)> {
    if let Some(solved) = &measured.solved
        && solved.width == width
        && solved.height == viewport.height
    {
        return solved.boxes.clone();
    }

    let solved = solve(direction, gap, children, width, viewport, measured);
    let boxes = solved.unwrap_or_else(|| {
        let share = width / children.len();
        children
            .iter()
            .enumerate()
            .map(|(index, (_, child))| (share, measured.lines(index, child, share, viewport)))
            .collect::<Vec<_>>()
    });
    measured.solved = Some(Solved {
        width,
        height: viewport.height,
        boxes: boxes.clone(),
    });

    boxes
}

/// The lines a layout draws with no height limit, from its children's drawings without drawing the
/// layout itself. With no height to share,
/// a column's boxes take their content's lines (a fixed box its size, a fitting box at least one), so
/// it is their sum and the gaps; a row is solved, and is its tallest cell.
pub(crate) fn natural_lines(
    direction: Direction,
    gap: usize,
    children: &[(Size, Element)],
    viewport: Viewport,
    measured: &mut Measured,
) -> usize {
    if children.is_empty() {
        return 0;
    }

    let gap = gap.min(MAX_GAP);
    let viewport = viewport.with_height(None);
    let width = viewport.width.unwrap_or(UNMEASURED_WIDTH);

    match direction {
        Direction::Column => {
            let lines = children
                .iter()
                .enumerate()
                .map(|(index, (size, child))| match size {
                    Size::Fixed(extent) => usize::from(*extent),
                    Size::Fit => measured.lines(index, child, width, viewport).max(1),
                    Size::Grow(_) => measured.lines(index, child, width, viewport),
                })
                .fold(0_usize, usize::saturating_add);

            lines.saturating_add(gap.saturating_mul(children.len() - 1))
        }
        Direction::Row => {
            // A box at least as tall as its child draws all of the child's lines, so each cell is the
            // shorter of the two.
            let boxes = boxes(direction, gap, children, width, viewport, measured);
            children
                .iter()
                .zip(&boxes)
                .enumerate()
                .map(|(index, ((_, child), &(w, h)))| match (w, h) {
                    (0, _) | (_, 0) => 0,
                    _ => measured.lines(index, child, w, viewport).min(h),
                })
                .max()
                .unwrap_or(0)
        }
    }
}

/// What measuring a layout's children drew, with no height limit: each child's drawing at each width
/// taffy asked about, and each child's natural width. Each is drawn once, however often taffy asks,
/// and kept for drawing the child into its box. The boxes last solved are kept with the width and
/// height they were solved at, and a child that is itself a layout keeps its own measures in `nested`.
#[derive(Default)]
pub(crate) struct Measured {
    drawn: HashMap<(usize, usize), String>,
    natural: HashMap<usize, usize>,
    nested: HashMap<usize, Measured>,
    solved: Option<Solved>,
}

/// Boxes solved at a layout's width and height.
struct Solved {
    width: usize,
    height: Option<usize>,
    boxes: Vec<(usize, usize)>,
}

impl Measured {
    /// Child `index` drawn `columns` wide with no height limit.
    fn drawn(&mut self, index: usize, child: &Element, columns: usize, viewport: Viewport) -> &str {
        let columns = columns.max(1);
        self.drawn.entry((index, columns)).or_insert_with(|| {
            let inside = Viewport {
                width: Some(columns),
                ..viewport
            }
            .with_height(None);

            draw(&mut self.nested, index, child, inside)
        })
    }

    /// How many lines child `index` takes drawn `columns` wide, with no height limit.
    fn lines(
        &mut self,
        index: usize,
        child: &Element,
        columns: usize,
        viewport: Viewport,
    ) -> usize {
        self.drawn(index, child, columns, viewport).lines().count()
    }

    /// The widest line child `index` draws when nothing limits its width.
    fn natural(&mut self, index: usize, child: &Element, viewport: Viewport) -> usize {
        *self.natural.entry(index).or_insert_with(|| {
            let inside = Viewport {
                width: None,
                ..viewport
            }
            .with_height(None);

            draw(&mut self.nested, index, child, inside)
                .lines()
                .map(visible_width)
                .max()
                .unwrap_or(0)
        })
    }
}

/// Child `index` drawn to `inside`, a layout from its own measures in `nested`.
fn draw(
    nested: &mut HashMap<usize, Measured>,
    index: usize,
    child: &Element,
    inside: Viewport,
) -> String {
    let Element::Layout {
        direction,
        gap,
        children,
    } = child
    else {
        return human::render(std::slice::from_ref(child), inside);
    };

    let mut out = String::new();
    let measured = nested.entry(index).or_default();
    render_measured(&mut out, *direction, *gap, children, inside, measured);

    match inside.width {
        Some(width) => fitted_lines(out, width, inside.theme.ellipsis()),
        None => out,
    }
}

fn solve(
    direction: Direction,
    gap: usize,
    children: &[(Size, Element)],
    width: usize,
    viewport: Viewport,
    measured: &mut Measured,
) -> Option<Vec<(usize, usize)>> {
    // Taffy's default tree reserves sixteen nodes, each a full style and layout cache: sized to the
    // leaves and their root instead, a solve allocates a fraction of that.
    let mut tree: TaffyTree<usize> = TaffyTree::with_capacity(children.len().saturating_add(1));
    let leaves = children
        .iter()
        .enumerate()
        .map(|(index, (size, _))| tree.new_leaf_with_context(leaf_style(direction, *size), index))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;

    let grows = children
        .iter()
        .any(|(size, _)| matches!(size, Size::Grow(_)));
    let fills_height = direction == Direction::Column && grows;
    let height = viewport.height.map(|lines| lines as f32);
    let root = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: match direction {
                    Direction::Row => FlexDirection::Row,
                    Direction::Column => FlexDirection::Column,
                },
                gap: match direction {
                    Direction::Row => Extent {
                        width: length(gap as f32),
                        height: zero(),
                    },
                    Direction::Column => Extent {
                        width: zero(),
                        height: length(gap as f32),
                    },
                },
                size: Extent {
                    width: length(width as f32),
                    height: match height {
                        Some(lines) if fills_height => length(lines),
                        _ => auto(),
                    },
                },
                max_size: Extent {
                    width: auto(),
                    height: height.map_or_else(auto, length),
                },
                ..Style::default()
            },
            &leaves,
        )
        .ok()?;

    let available = Extent {
        width: AvailableSpace::Definite(width as f32),
        height: height.map_or(AvailableSpace::MaxContent, AvailableSpace::Definite),
    };
    tree.compute_layout_with_measure(root, available, |inputs, _node, context, style| {
        taffy::compute_leaf_layout(
            inputs,
            style,
            |_, _| 0.0,
            |known, space| {
                let Some(&mut index) = context else {
                    return Extent::ZERO;
                };
                let child = &children[index].1;
                let offered = known.width.unwrap_or_else(|| match space.width {
                    AvailableSpace::Definite(columns) => columns,
                    AvailableSpace::MinContent => 0.0,
                    AvailableSpace::MaxContent => measured.natural(index, child, viewport) as f32,
                });
                let columns = offered.max(0.0) as usize;

                Extent {
                    width: offered,
                    height: known
                        .height
                        .unwrap_or_else(|| measured.lines(index, child, columns, viewport) as f32),
                }
            },
        )
    })
    .ok()?;

    leaves
        .iter()
        .map(|&leaf| {
            let layout = tree.layout(leaf).ok()?;
            Some((
                layout.size.width.max(0.0) as usize,
                layout.size.height.max(0.0) as usize,
            ))
        })
        .collect()
}

/// A child's flex style along the layout's direction. A growing child starts from nothing and takes
/// its share; a fixed child is its size exactly; a fitting child starts from its content's size,
/// which taffy asks the measure for, and shrinks when the room is short. A fitting child keeps at
/// least one line (or column), so the larger children give up their room first and a one-line header
/// never shrinks away; past that, the layout overflows and the frame's height cut marks it. No other
/// child has a minimum, so content that does not fit is cut inside its box rather than pushing the box
/// wider.
fn leaf_style(direction: Direction, size: Size) -> Style {
    let (grow, shrink, basis) = match size {
        Size::Grow(share) => (f32::from(share), 1.0, length(0.0)),
        Size::Fixed(extent) => (0.0, 0.0, length(f32::from(extent))),
        Size::Fit => (0.0, 1.0, auto()),
    };
    let least = if size == Size::Fit { 1.0 } else { 0.0 };
    let floor = match direction {
        Direction::Row => Extent {
            width: length(least),
            height: auto(),
        },
        Direction::Column => Extent {
            width: auto(),
            height: length(least),
        },
    };

    Style {
        flex_grow: grow,
        flex_shrink: shrink,
        flex_basis: basis,
        min_size: floor,
        ..Style::default()
    }
}

/// A child drawn inside a `columns` by `lines` box: its fitted render, at most `lines` lines.
///
/// A drawing measured at this width is used instead of drawing again: when it fits, it is the fitted
/// render, and when it is taller, the fitted render of a child the engine does not window is that
/// drawing cut to the box.
fn cell<'a>(
    measured: &'a Measured,
    index: usize,
    child: &Element,
    columns: usize,
    lines: usize,
    viewport: Viewport,
) -> Cow<'a, str> {
    if columns == 0 || lines == 0 {
        return Cow::Borrowed("");
    }
    let inside = Viewport {
        width: Some(columns),
        ..viewport
    }
    .with_height(Some(lines));
    if let Some(drawn) = measured.drawn.get(&(index, columns)) {
        // Lines are counted as the frame's height cut counts them, by their newlines.
        if drawn.matches('\n').count() <= lines {
            return Cow::Borrowed(drawn);
        }
        if !human::is_windowed(child) {
            return Cow::Owned(human::clipped(drawn, lines, inside));
        }
    }

    Cow::Owned(human::render(std::slice::from_ref(child), inside))
}

/// The columns a drawn line occupies, its escape sequences taking none.
pub(crate) fn visible_width(line: &str) -> usize {
    let mut columns = 0;
    let mut rest = line;
    while !rest.is_empty() {
        if let Some(sequence) = escape_at(rest) {
            rest = &rest[sequence.len()..];
            continue;
        }
        let grapheme = rest.graphemes(true).next().unwrap_or(rest);
        columns += grapheme.width();
        rest = &rest[grapheme.len()..];
    }

    columns
}

/// `line` cut or padded to exactly `columns` display columns. Escape sequences pass through and take
/// no columns; a cut line that carried any styling ends with a reset, so its style never leaks into
/// the box beside it.
pub(crate) fn fitted(line: &str, columns: usize) -> String {
    let mut out = String::with_capacity(line.len() + columns);
    push_width(&mut out, line, columns, true);

    out
}

/// Constrains every line in `rendered` to `columns`, preserving its newline structure and marking a
/// cut with `ellipsis` when at least one of its columns is available.
pub(crate) fn fitted_lines(rendered: String, columns: usize, ellipsis: &str) -> String {
    if rendered
        .split('\n')
        .all(|line| visible_width(line) <= columns)
    {
        return rendered;
    }

    let mut out = String::with_capacity(rendered.len());
    for segment in rendered.split_inclusive('\n') {
        let (line, newline) = segment
            .strip_suffix('\n')
            .map_or((segment, ""), |line| (line, "\n"));
        if visible_width(line) > columns {
            push_clipped(&mut out, line, columns, ellipsis);
        } else {
            out.push_str(line);
        }
        out.push_str(newline);
    }

    out
}

/// Writes a clipped line, reserving its last columns for the selected ellipsis. When the viewport is
/// narrower than that glyph, its fitting prefix is the only possible width-safe marker.
fn push_clipped(out: &mut String, line: &str, columns: usize, ellipsis: &str) {
    let ellipsis_width = visible_width(ellipsis);
    if ellipsis_width > columns {
        push_width(out, ellipsis, columns, false);

        return;
    }

    let content_width = columns - ellipsis_width;
    if content_width > 0 {
        push_width(out, line, content_width, false);
    }
    out.push_str(ellipsis);
}

/// Ends the line `out` holds from `start` on: its trailing spaces dropped, then a newline.
fn end_line(out: &mut String, start: usize) {
    let kept = out[start..].trim_end_matches(' ').len();
    out.truncate(start + kept);
    out.push('\n');
}

/// [`fitted`], written onto the end of `out`.
fn push_fitted(out: &mut String, line: &str, columns: usize) {
    push_width(out, line, columns, true);
}

/// `line` constrained to `columns`, optionally padded to fill the remaining columns.
fn push_width(out: &mut String, line: &str, columns: usize, pad: bool) {
    let mut used = 0;
    let mut styled = false;
    let mut rest = line;
    while !rest.is_empty() {
        if let Some(sequence) = escape_at(rest) {
            out.push_str(sequence);
            styled = true;
            rest = &rest[sequence.len()..];
            continue;
        }
        let grapheme = rest.graphemes(true).next().unwrap_or(rest);
        if used + grapheme.width() > columns {
            if styled {
                out.push_str("\u{1b}[0m");
            }
            break;
        }
        out.push_str(grapheme);
        used += grapheme.width();
        rest = &rest[grapheme.len()..];
    }
    if pad {
        out.extend(std::iter::repeat_n(' ', columns.saturating_sub(used)));
    }
}

/// The escape sequence `text` starts with, if any: a CSI sequence through its final byte, or an
/// escape and the one byte after it.
fn escape_at(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&0x1b) {
        return None;
    }
    if bytes.get(1) != Some(&b'[') {
        return Some(&text[..text.len().min(2)]);
    }

    let end = bytes[2..]
        .iter()
        .position(|byte| (0x40..=0x7e).contains(byte))
        .map_or(text.len(), |at| at + 3);

    Some(&text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::element::Tone;
    use crate::theme::{Brand, Depth, Glyphs, Ground, Theme};

    fn plain(width: usize, height: Option<usize>) -> Viewport {
        Viewport {
            theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
            color: false,
            width: Some(width),
            height,
        }
    }

    fn note(text: &str) -> Element {
        Element::message(Tone::Info, text)
    }

    fn drawn(
        direction: Direction,
        gap: usize,
        children: Vec<(Size, Element)>,
        viewport: Viewport,
    ) -> String {
        let mut out = String::new();
        render(&mut out, direction, gap, &children, viewport);
        out
    }

    /// The display column `needle` starts at on the first line holding it.
    fn column_of(rendered: &str, needle: &str) -> Option<usize> {
        rendered.lines().find_map(|line| {
            let at = line.find(needle)?;
            Some(line[..at].width())
        })
    }

    #[test]
    fn growing_children_share_a_row_and_the_gap_sits_between_them() {
        let rendered = drawn(
            Direction::Row,
            2,
            vec![
                (Size::Grow(1), note("LEFT")),
                (Size::Grow(1), note("RIGHT")),
            ],
            plain(40, None),
        );

        // (40 - 2) / 2 = 19 columns each: the right box starts at 19 + 2 = 21, and a message draws
        // its text 5 columns into its box.
        assert_eq!(column_of(&rendered, "RIGHT"), Some(26), "{rendered}");
        assert!(
            rendered.lines().all(|line| line.width() <= 40),
            "{rendered}"
        );
    }

    #[test]
    fn a_fixed_child_takes_exactly_its_columns() {
        let rendered = drawn(
            Direction::Row,
            1,
            vec![
                (Size::Fixed(12), note("FIX")),
                (Size::Grow(1), note("REST")),
            ],
            plain(50, None),
        );

        // The second box starts at 12 + 1.
        assert_eq!(column_of(&rendered, "REST"), Some(18), "{rendered}");
    }

    #[test]
    fn grow_shares_are_proportional() {
        let rendered = drawn(
            Direction::Row,
            0,
            vec![(Size::Grow(1), note("ONE")), (Size::Grow(3), note("THREE"))],
            plain(40, None),
        );

        // A quarter of 40 is 10: the second box starts at column 10.
        assert_eq!(column_of(&rendered, "THREE"), Some(15), "{rendered}");
    }

    #[test]
    fn a_column_stacks_children_and_a_growing_child_fills_the_height() {
        let rendered = drawn(
            Direction::Column,
            0,
            vec![
                (Size::Grow(1), note("TOP")),
                (Size::Fixed(1), note("FOOTER")),
            ],
            plain(40, Some(10)),
        );
        let lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(lines.len(), 10, "{rendered}");
        assert!(
            lines[0].contains("TOP") && lines[9].contains("FOOTER"),
            "{rendered}"
        );
    }

    #[test]
    fn a_fit_child_in_a_column_takes_its_own_lines_and_a_growing_child_the_rest() {
        let head = crate::element::Element::facts(None, [("one", "1"), ("two", "2")]);
        let own = Measured::default().lines(0, &head, 40, plain(40, Some(10)));
        let rendered = drawn(
            Direction::Column,
            0,
            vec![
                (Size::Fit, head),
                (Size::Grow(1), note("BODY")),
                (Size::Fixed(1), note("FOOT")),
            ],
            plain(40, Some(10)),
        );
        let drawn_lines: Vec<&str> = rendered.lines().collect();

        assert!(own >= 2, "{own}");
        assert_eq!(drawn_lines.len(), 10, "{rendered}");
        assert!(drawn_lines[own].contains("BODY"), "{rendered}");
        assert!(drawn_lines[9].contains("FOOT"), "{rendered}");
    }

    #[test]
    fn a_fit_child_in_a_row_takes_its_natural_width() {
        let label = note("LABEL");
        let own = Measured::default().natural(0, &label, plain(50, None));
        let rendered = drawn(
            Direction::Row,
            1,
            vec![(Size::Fit, label), (Size::Grow(1), note("REST"))],
            plain(50, None),
        );

        // The second box starts after the label's own width and the gap; a message draws its text
        // 5 columns into its box.
        assert_eq!(
            column_of(&rendered, "REST"),
            Some(own + 1 + 5),
            "{rendered}"
        );
    }

    #[test]
    fn a_fit_child_taller_than_the_room_gives_way() {
        let tall =
            crate::element::Element::listing(None, (0..20).map(|index| format!("item-{index}")));
        let rendered = drawn(
            Direction::Column,
            0,
            vec![(Size::Fit, tall), (Size::Fixed(1), note("FOOT"))],
            plain(40, Some(5)),
        );
        let drawn_lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(drawn_lines.len(), 5, "{rendered}");
        assert!(drawn_lines[4].contains("FOOT"), "{rendered}");
    }

    #[test]
    fn a_one_line_fit_child_never_shrinks_away() {
        let list =
            crate::element::Element::listing(None, (0..40).map(|index| format!("item-{index}")));
        let rendered = drawn(
            Direction::Column,
            0,
            vec![
                (Size::Fit, Element::line("HEADER")),
                (Size::Fit, list),
                (Size::Fit, Element::line("FOOTER")),
            ],
            plain(40, Some(12)),
        );
        let drawn_lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(drawn_lines.len(), 12, "{rendered}");
        assert!(drawn_lines[0].contains("HEADER"), "{rendered}");
        assert!(drawn_lines[11].contains("FOOTER"), "{rendered}");
    }

    #[test]
    fn fit_children_past_the_room_end_in_a_visible_cut_not_a_silent_gap() {
        let mut children: Vec<(Size, Element)> = (0..10)
            .map(|index| (Size::Fit, Element::line(format!("ROW-{index}"))))
            .collect();
        children.push((Size::Grow(1), note("BODY")));
        let rendered = human::render(
            &[Element::Layout {
                direction: Direction::Column,
                gap: 0,
                children,
            }],
            plain(40, Some(8)),
        );
        let rows: Vec<usize> = rendered
            .lines()
            .filter_map(|line| line.strip_prefix("ROW-")?.parse().ok())
            .collect();

        assert_eq!(rendered.lines().count(), 8, "{rendered}");
        assert_eq!(rows, (0..rows.len()).collect::<Vec<_>>(), "{rendered}");
        assert!(
            rendered
                .lines()
                .last()
                .is_some_and(|line| line.contains("more")),
            "{rendered}"
        );
    }

    #[test]
    fn a_growing_child_gives_up_its_room_before_a_fit_child_shrinks() {
        let tall =
            crate::element::Element::listing(None, (0..20).map(|index| format!("item-{index}")));
        let rendered = drawn(
            Direction::Column,
            0,
            vec![(Size::Fit, tall), (Size::Grow(1), note("BODY"))],
            plain(40, Some(5)),
        );

        assert_eq!(rendered.lines().count(), 5, "{rendered}");
        assert!(!rendered.contains("BODY"), "{rendered}");
    }

    #[test]
    fn a_one_line_box_shows_the_start_of_what_does_not_fit_and_marks_the_cut() {
        let rendered = drawn(
            Direction::Column,
            0,
            vec![(
                Size::Fixed(1),
                Element::line("q quit  a acknowledge  d digest  r refresh  s search"),
            )],
            plain(30, None),
        );
        let drawn_lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(drawn_lines.len(), 1, "{rendered}");
        assert!(
            drawn_lines[0].starts_with("q quit  a acknowledge"),
            "{rendered}"
        );
        assert!(drawn_lines[0].trim_end().ends_with("..."), "{rendered}");
        assert!(drawn_lines[0].width() <= 30, "{rendered}");
    }

    #[test]
    fn a_two_line_box_shows_its_first_line_and_counts_the_rest() {
        let list =
            crate::element::Element::listing(None, (0..5).map(|index| format!("item-{index}")));
        let rendered = drawn(
            Direction::Column,
            0,
            vec![(Size::Fixed(2), list)],
            plain(30, None),
        );
        let drawn_lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(drawn_lines.len(), 2, "{rendered}");
        assert!(drawn_lines[0].contains("item-0"), "{rendered}");
        assert!(drawn_lines[1].contains("4 more lines"), "{rendered}");
    }

    #[test]
    fn a_row_nests_inside_a_column() {
        let row = Element::Layout {
            direction: Direction::Row,
            gap: 1,
            children: vec![
                (Size::Grow(1), note("A-CELL")),
                (Size::Grow(1), note("B-CELL")),
            ],
        };
        let rendered = drawn(
            Direction::Column,
            0,
            vec![(Size::Fixed(1), row), (Size::Fixed(1), note("WIDE-ROW"))],
            plain(60, None),
        );
        let lines: Vec<&str> = rendered.lines().collect();

        assert!(
            lines[0].contains("A-CELL") && lines[0].contains("B-CELL"),
            "{rendered}"
        );
        assert!(lines[1].contains("WIDE-ROW"), "{rendered}");
    }

    #[test]
    fn a_zero_size_child_draws_nothing_and_breaks_nothing() {
        let rendered = drawn(
            Direction::Row,
            0,
            vec![
                (Size::Fixed(0), note("GONE")),
                (Size::Grow(1), note("HERE")),
            ],
            plain(30, None),
        );

        assert!(
            !rendered.contains("GONE") && rendered.contains("HERE"),
            "{rendered}"
        );
    }

    #[test]
    fn a_long_list_in_a_short_box_windows_around_its_active_item() {
        let list = Element::ChoiceList {
            label: "Pick".to_string(),
            items: (0..100).map(|index| format!("item-{index}")).collect(),
            active: 50,
            filter: None,
        };
        let rendered = drawn(
            Direction::Column,
            0,
            vec![(Size::Fixed(6), list), (Size::Fixed(1), note("BELOW"))],
            plain(40, None),
        );
        let lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(lines.len(), 7, "{rendered}");
        assert!(
            rendered.contains("item-50") && lines[6].contains("BELOW"),
            "{rendered}"
        );
    }

    #[test]
    fn every_row_line_is_exactly_as_wide_as_its_boxes_even_with_wide_graphemes() {
        let rendered = drawn(
            Direction::Row,
            1,
            vec![
                (Size::Fixed(8), note("日本語日本語")),
                (Size::Fixed(8), note("x")),
            ],
            plain(40, None),
        );

        assert!(
            rendered.lines().all(|line| line.width() <= 17),
            "{rendered}"
        );
        assert!(rendered.contains('x'), "{rendered}");
    }

    #[test]
    fn a_cut_styled_line_resets_its_style() {
        assert_eq!(
            fitted("\u{1b}[31mabcdef\u{1b}[0m", 3),
            "\u{1b}[31mabc\u{1b}[0m"
        );
        assert_eq!(fitted("ab", 4), "ab  ");
        assert_eq!(visible_width("\u{1b}[1;34mdesk\u{1b}[0m"), 4);
    }

    #[test]
    fn final_width_pass_preserves_lines_and_resets_cut_styles() {
        let rendered = "\u{1b}[31mabcdef\u{1b}[0m\nshort\nlast".to_owned();
        let fitted = fitted_lines(rendered, 4, "...");

        assert_eq!(fitted, "\u{1b}[31ma\u{1b}[0m...\ns...\nlast");
        assert!(fitted.lines().all(|line| visible_width(line) <= 4));
        assert_eq!(fitted_lines("abcdef\n".to_owned(), 4, "…"), "abc…\n");
        assert_eq!(fitted_lines("abcdef\n".to_owned(), 2, "..."), "..\n");
    }

    #[test]
    fn direct_layout_gaps_are_clamped() {
        let children = vec![(Size::Fit, note("a")), (Size::Fit, note("b"))];
        let lines = natural_lines(
            Direction::Column,
            usize::MAX,
            &children,
            plain(20, None),
            &mut Measured::default(),
        );

        assert_eq!(lines, MAX_GAP + 2);
    }

    #[test]
    fn two_columns_above_a_full_width_row() {
        let top = Element::Layout {
            direction: Direction::Row,
            gap: 2,
            children: vec![
                (Size::Grow(1), note("queue backed up")),
                (Size::Fixed(20), note("3 open")),
            ],
        };
        let rendered = drawn(
            Direction::Column,
            1,
            vec![
                (Size::Fixed(1), top),
                (Size::Fixed(1), note("all systems nominal")),
            ],
            plain(60, None),
        );

        assert_eq!(
            rendered,
            // A 38-column box, the 2-column gap, then the 20-column box from column 40.
            "  -  queue backed up                      -  3 open\n\n  -  all systems nominal\n",
        );
    }

    #[test]
    fn a_layout_counts_the_lines_it_draws_with_no_height_limit() {
        let items = |count: usize| {
            crate::element::Element::listing(None, (0..count).map(|i| format!("item-{i}")))
        };
        let open = plain(40, None);
        let layouts = [
            (
                Direction::Column,
                0,
                vec![(Size::Grow(1), items(10)), (Size::Grow(2), items(10))],
            ),
            (
                Direction::Column,
                1,
                vec![(Size::Grow(1), items(3)), (Size::Grow(3), items(10))],
            ),
            (
                Direction::Column,
                2,
                vec![
                    (Size::Fit, items(3)),
                    (Size::Grow(1), items(10)),
                    (Size::Fixed(2), items(10)),
                ],
            ),
            (
                Direction::Column,
                0,
                vec![
                    (Size::Fit, Element::line("")),
                    (Size::Grow(1), note("BODY")),
                ],
            ),
            (
                Direction::Row,
                2,
                vec![(Size::Grow(1), items(4)), (Size::Fit, items(7))],
            ),
        ];

        for (direction, gap, children) in layouts {
            let counted = natural_lines(direction, gap, &children, open, &mut Measured::default());
            let rendered = drawn(direction, gap, children, open);

            assert_eq!(counted, rendered.lines().count(), "{rendered}");
        }
    }
}
