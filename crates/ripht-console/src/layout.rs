//! The layout container: children side by side or stacked, each drawn inside the box taffy's flexbox
//! solver gives it.
//!
//! ```text
//! render(direction, gap, children, viewport)
//! -> taffy: one flex container, one leaf per child      grow -> flex share, fixed -> exact size,
//!                                                       fit -> content size
//!    leaf measure: draw the child at the offered width, count its lines
//! -> each child drawn at its box                        lists window, text folds, the rest is cut
//! -> a row joins the boxes line by line                 each line cut or padded to its box's width
//!    a column stacks them
//! ```
//!
//! Every child is a leaf, a nested layout included: it is measured by drawing it, so taffy never
//! needs the tree below it.

use std::fmt::Write;

use taffy::prelude::{
    AvailableSpace, Display, FlexDirection, Size as Extent, Style, TaffyTree, auto, length, zero,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::element::{Direction, Element, Size};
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
    if children.is_empty() {
        return;
    }

    let width = viewport.width.unwrap_or(UNMEASURED_WIDTH);
    let boxes = boxes(direction, gap, children, width, viewport);
    let cells: Vec<Vec<String>> = children
        .iter()
        .zip(&boxes)
        .map(|((_, child), &(w, h))| cell(child, w, h, viewport))
        .collect();

    match direction {
        Direction::Row => {
            let tallest = cells.iter().map(Vec::len).max().unwrap_or(0);
            let last = cells.len() - 1;
            for line in 0..tallest {
                let mut joined = String::new();
                for (index, (cell, &(w, _))) in cells.iter().zip(&boxes).enumerate() {
                    joined.push_str(&fitted(cell.get(line).map_or("", String::as_str), w));
                    if index != last {
                        joined.push_str(&" ".repeat(gap));
                    }
                }
                let _ = writeln!(out, "{}", joined.trim_end_matches(' '));
            }
        }
        Direction::Column => {
            // Every box keeps its full height, so a short child leaves blank lines rather than pulling
            // the children below it up.
            for (index, (cell, &(w, h))) in cells.iter().zip(&boxes).enumerate() {
                if index != 0 {
                    out.push_str(&"\n".repeat(gap));
                }
                for line in 0..h {
                    let drawn = fitted(cell.get(line).map_or("", String::as_str), w);
                    let _ = writeln!(out, "{}", drawn.trim_end_matches(' '));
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
fn boxes(
    direction: Direction,
    gap: usize,
    children: &[(Size, Element)],
    width: usize,
    viewport: Viewport,
) -> Vec<(usize, usize)> {
    let solved = solve(direction, gap, children, width, viewport);

    solved.unwrap_or_else(|| {
        let share = width / children.len();
        children
            .iter()
            .map(|(_, child)| (share, lines(child, share, viewport)))
            .collect()
    })
}

fn solve(
    direction: Direction,
    gap: usize,
    children: &[(Size, Element)],
    width: usize,
    viewport: Viewport,
) -> Option<Vec<(usize, usize)>> {
    let mut tree: TaffyTree<usize> = TaffyTree::new();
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
                    AvailableSpace::MaxContent => natural_width(child, viewport) as f32,
                });
                let columns = offered.max(0.0) as usize;

                Extent {
                    width: offered,
                    height: known
                        .height
                        .unwrap_or_else(|| lines(child, columns, viewport) as f32),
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
/// child has a minimum, so content that doesn't fit is cut inside its box rather than pushing the box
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

/// A child drawn inside a `columns` by `lines` box: the lines of its fitted render, at most `lines`.
fn cell(child: &Element, columns: usize, lines: usize, viewport: Viewport) -> Vec<String> {
    if columns == 0 || lines == 0 {
        return Vec::new();
    }

    let inside = Viewport {
        width: Some(columns),
        ..viewport
    }
    .with_height(Some(lines));

    human::render(std::slice::from_ref(child), inside)
        .lines()
        .take(lines)
        .map(str::to_owned)
        .collect()
}

/// How many lines `child` takes drawn `columns` wide, with no height limit.
fn lines(child: &Element, columns: usize, viewport: Viewport) -> usize {
    let inside = Viewport {
        width: Some(columns.max(1)),
        ..viewport
    }
    .with_height(None);

    human::render(std::slice::from_ref(child), inside)
        .lines()
        .count()
}

/// The widest line `child` draws when nothing limits its width.
fn natural_width(child: &Element, viewport: Viewport) -> usize {
    let inside = Viewport {
        width: None,
        ..viewport
    }
    .with_height(None);

    human::render(std::slice::from_ref(child), inside)
        .lines()
        .map(visible_width)
        .max()
        .unwrap_or(0)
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
    out.push_str(&" ".repeat(columns.saturating_sub(used)));

    out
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
        let head = crate::element::facts(None, [("one", "1"), ("two", "2")]);
        let own = lines(&head, 40, plain(40, Some(10)));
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
        let own = natural_width(&label, plain(50, None));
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
        let tall = crate::element::listing(None, (0..20).map(|index| format!("item-{index}")));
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
        let list = crate::element::listing(None, (0..40).map(|index| format!("item-{index}")));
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
        let tall = crate::element::listing(None, (0..20).map(|index| format!("item-{index}")));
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
        let list = crate::element::listing(None, (0..5).map(|index| format!("item-{index}")));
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
}
