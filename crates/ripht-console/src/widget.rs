//! Rendering for the interactive-widget elements.
//!
//! These are the prompt widgets — spinners, input fields, choice lists, progress bars, trees. The
//! division of labor is the point: a PHP prompt over the reactor emits only **reified state** (a
//! message, a frame counter, a cursor position, an active index), and this module owns **everything
//! visual** — the glyph sets, their ASCII fallbacks, cursor placement, animation frames, bar fills,
//! highlighting, width. No glyph or layout decision ever lives in the caller; PHP says *what*, Rust
//! draws *how*. Every function here is pure `state -> String` (via [`Viewport`]), so each widget is
//! golden-testable without a terminal, exactly like the report renderer.

use std::fmt::Write;

use crate::terminal::Viewport;
use crate::theme::Glyphs;

/// Columns held back on the left, matching the report renderer's gutter.
const GUTTER: &str = "  ";

/// The braille spinner cycle. Ten frames read as smooth rotation on a Unicode terminal.
const SPINNER_UNICODE: [&str; 10] = [
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];

/// The ASCII spinner cycle for a terminal that can't draw braille — the classic four-step baton.
const SPINNER_ASCII: [&str; 4] = ["-", "\\", "|", "/"];

/// A spinner: the accent-styled current frame glyph, then the message.
///
/// The caller supplies a monotonic `frame` counter; the engine picks the glyph set for the resolved
/// [`Glyphs`] and renders `frames[frame % frames.len()]`. The two sets have different lengths, so each
/// cycles at its own rate — the caller never needs to know which set is in play. The message is body
/// text and is never repainted.
pub(crate) fn render_spinner(out: &mut String, message: &str, frame: usize, viewport: Viewport) {
    let frames: &[&str] = match viewport.theme.glyphs {
        Glyphs::Unicode => &SPINNER_UNICODE,
        Glyphs::Ascii => &SPINNER_ASCII,
    };
    let glyph = frames[frame % frames.len()];
    let accent = viewport.style(viewport.theme.accent());

    let _ = writeln!(out, "{GUTTER}{accent}{glyph}{accent:#}  {message}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Brand, Depth, Ground, Theme};

    fn viewport(glyphs: Glyphs, color: bool) -> Viewport {
        Viewport {
            theme: Theme::new(Depth::Full, glyphs, Ground::Dark, Brand::default()),
            color,
            width: None,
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

    /// An ASCII terminal can't draw braille, so the spinner falls back to the baton — no Unicode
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
}
