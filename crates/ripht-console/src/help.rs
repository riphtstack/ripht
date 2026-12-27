//! The argument parser remains the source of truth for command structure,
//! usage, and argument text. This module only applies the resolved terminal
//! colors and glyphs to that text, keeping help in sync with the parser while
//! giving it the same chrome as reports.
//!
//! The mark is drawn separately and never reaches this text, so nothing here
//! has to tell chrome apart from what the parser wrote. The one tool-specific
//! input is the program name — the invocation line the parser emits — passed in
//! rather than hardcoded, so this crate holds no product identity.

use std::fmt::Write;

use crate::terminal::Viewport;

const GUTTER: &str = "  ";

/// Styles one screen of parser-generated help, accenting `program`'s own
/// invocation lines.
///
/// `program` is the binary's invoked name (for example `"ripht"`); a line that
/// opens with it is the tool speaking as itself and takes the accent, the way a
/// heading takes the mark. Existing indentation and column alignment from the
/// argument parser are preserved verbatim.
///
/// # Examples
///
/// ```rust
/// use ripht_console::help;
/// use ripht_console::terminal::Viewport;
/// use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
///
/// let viewport = Viewport {
///     theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
///     color: false,
///     width: None,
///     height: None,
/// };
///
/// let styled = help::render("Usage: mytool\n\nCommands:\n  check  Verify setup", "mytool", viewport);
/// assert_eq!(styled, "  Usage: mytool\n\n  Commands:\n    check  Verify setup\n");
/// ```
pub fn render(text: &str, program: &str, viewport: Viewport) -> String {
    let theme = viewport.theme;
    let mark = viewport.style(theme.mark());
    let accent = viewport.style(theme.accent());
    let muted = viewport.style(theme.muted());
    let error = viewport.style(theme.error());
    let invocation = format!("{program} ");
    let mut output = String::new();

    for line in text.lines() {
        let line = line.trim_end();

        if line.is_empty() {
            output.push('\n');

            continue;
        }

        if line.starts_with(&invocation) {
            let _ = writeln!(output, "{GUTTER}{accent}{line}{accent:#}");

            continue;
        }

        if is_heading(line) {
            let _ = writeln!(output, "{GUTTER}{mark}{line}{mark:#}");

            continue;
        }

        if line.starts_with("error:") {
            let _ = writeln!(output, "{GUTTER}{error}{line}{error:#}");

            continue;
        }

        if let Some((indent, label, gap, detail)) = split_row(line) {
            let _ = writeln!(
                output,
                "{GUTTER}{indent}{mark}{label}{mark:#}{gap}{muted}{detail}{muted:#}"
            );

            continue;
        }

        let _ = writeln!(output, "{GUTTER}{line}");
    }

    output
}

fn is_heading(line: &str) -> bool {
    matches!(
        line,
        "Commands:" | "Options:" | "Quick start:" | "Examples:" | "Arguments:" | "Possible values:"
    ) || line.starts_with("Usage:")
        || line.ends_with(" usage:")
}

/// Splits a help line into indent, label, gap, and detail, exactly as the parser
/// laid it out.
///
/// The indent nests a row under its heading and the gap lines up descriptions
/// in a column; normalizing either would move the row out of its section.
fn split_row(line: &str) -> Option<(&str, &str, &str, &str)> {
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    let boundary = trimmed.find("  ")?;
    let (label, rest) = trimmed.split_at(boundary);
    let detail = rest.trim_start();
    let gap = &rest[..rest.len() - detail.len()];

    if label.is_empty() || detail.is_empty() {
        return None;
    }

    Some((indent, label, gap, detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Brand, Depth, Glyphs, Ground, Theme};

    fn viewport() -> Viewport {
        Viewport {
            theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
            color: false,
            width: None,
            height: None,
        }
    }

    #[test]
    fn keeps_parser_help_content_and_adds_a_final_newline() {
        let rendered = render(
            "Usage: ripht\n\nCommands:\n  info  Inspect facts",
            "ripht",
            viewport(),
        );

        assert_eq!(
            rendered,
            "  Usage: ripht\n\n  Commands:\n    info  Inspect facts\n"
        );
    }

    /// The parser nests a row under its heading and pads every label in a section
    /// to one width. Both are decisions about where a row sits, and a renderer
    /// that normalizes them away moves rows out of the sections they belong to
    /// and leaves the descriptions ragged.
    #[test]
    fn a_rows_place_in_the_layout_survives_being_styled() {
        let rendered = render(
            "Commands:\n  info      Inspect facts\n  composer  Run Composer",
            "ripht",
            viewport(),
        );

        assert_eq!(
            rendered,
            "  Commands:\n    info      Inspect facts\n    composer  Run Composer\n"
        );
    }

    /// The parser writes the text this receives and may start a line with any
    /// character a help entry needs. Styling depends on where a line sits, never
    /// on the character it opens with; the mark never reaches this text.
    #[test]
    fn a_line_is_not_chrome_because_of_the_character_it_opens_with() {
        let viewport = Viewport {
            theme: Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, Brand::default()),
            color: true,
            width: None,
            height: None,
        };

        for line in ["| Ripht |", "_ underscored", "version 0.3", "git abc"] {
            let rendered = render(line, "ripht", viewport);

            assert!(rendered.contains(line), "{line} was altered");
            assert!(
                !rendered.contains('\u{1b}'),
                "{line} was styled as though it were chrome",
            );
        }
    }

    #[test]
    fn colors_are_emitted_only_when_the_viewport_allows_them() {
        let viewport = Viewport {
            theme: Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, Brand::default()),
            color: true,
            width: None,
            height: None,
        };
        let rendered = render("Commands:\n  info  Inspect facts", "ripht", viewport);

        assert!(rendered.contains('\u{1b}'));
        assert!(rendered.contains("Commands:"));
        assert!(rendered.contains("info"));
    }

    /// A line that opens with the program's own name is the tool speaking as
    /// itself and takes the accent.
    #[test]
    fn styles_the_programs_own_invocation_line() {
        let viewport = Viewport {
            theme: Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, Brand::default()),
            color: true,
            width: None,
            height: None,
        };
        let rendered = render("ripht 0.3.0-beta.1 build 123", "ripht", viewport);

        assert!(rendered.contains("ripht 0.3.0-beta.1 build 123"));
        assert!(rendered.contains('\u{1b}'));
    }

    /// The program name is injected, so a different tool accents its own
    /// invocation and never the string `ripht`.
    #[test]
    fn the_accented_invocation_follows_the_injected_program_name() {
        let viewport = Viewport {
            theme: Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, Brand::default()),
            color: true,
            width: None,
            height: None,
        };
        let rendered = render("acme info\nripht info", "acme", viewport);
        let lines: Vec<&str> = rendered.lines().collect();

        // The `acme` line is accented (carries an escape); the `ripht` line is a
        // plain row.
        assert!(lines[0].contains('\u{1b}'), "{rendered:?}");
        assert!(!lines[1].contains('\u{1b}'), "{rendered:?}");
    }
}
