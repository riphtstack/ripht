//! A long-running command has one commentary writer. It hands reports and
//! permanent lines here; this type alone decides whether it can redraw a card
//! in place or must append a pipe-safe transcript. An attended terminal gets the
//! live redraw; a pipe or a file gets each report once, plainly, in order.
//!
//! The brand is injected once at construction and carried into every viewport
//! the region measures, so the crate holds no product identity of its own.

use std::{fmt::Write as _, io};

use crate::human;
use crate::report::{Report, Stream};
use crate::terminal::{Viewport, attended};
use crate::theme::Brand;

const MIN_LIVE_WIDTH: usize = 20;

/// A commentary terminal while a long-running command owns it.
///
/// Reports become one commentary card even when their elements originated on
/// the answer stream: a live run has no answer stream, and every item describes
/// what is happening and must stay ordered with the lifecycle output around it.
///
/// On an attended terminal wide enough to redraw in place, [`Self::replace`]
/// updates the live card and [`Self::write_report`] / [`Self::write_line`]
/// print permanent lines above it before redrawing the card underneath. On a
/// pipe or narrow terminal, every update appends plain text once without cursor
/// control escapes.
///
/// # Examples
///
/// ```rust,no_run
/// use ripht_console::element::{Element, Tone};
/// use ripht_console::live::LiveRegion;
/// use ripht_console::report::Report;
/// use ripht_console::theme::Brand;
///
/// let mut region = LiveRegion::commentary(Brand::default(), None);
/// region.replace(&Report::new().noting(Element::status(Tone::Info, "starting")))?;
/// region.write_line("worker 1 ready")?;
/// region.finish(&Report::new().succeeding("stopped cleanly"))?;
/// region.close()?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct LiveRegion {
    terminal: console::Term,
    viewport: Viewport,
    brand: Brand,
    ground_override: Option<&'static str>,
    attended: bool,
    measures_viewport: bool,
    card: Option<Report>,
    rows: usize,
    cursor_hidden: bool,
}

impl LiveRegion {
    /// Opens the commentary terminal for the one live-region owner, rendering
    /// with `brand`.
    ///
    /// `ground_override` names an environment variable honored for an explicit
    /// `light`/`dark` choice (see [`crate::theme::Theme::detect`]); pass `None`
    /// to consult only the terminal's own report.
    pub fn commentary(brand: Brand, ground_override: Option<&'static str>) -> Self {
        let viewport = Viewport::of(Stream::Commentary, brand, ground_override);

        Self::measuring_terminal(
            console::Term::stderr(),
            viewport,
            brand,
            ground_override,
            attended(),
        )
    }

    /// Replaces the current card when the commentary stream is an attended
    /// terminal. A pipe receives the same report as a fresh record.
    pub fn replace(&mut self, report: &Report) -> io::Result<()> {
        self.card = Some(report.clone());

        self.draw_card(report, true)
    }

    /// Writes a final report permanently while keeping a live copy until close.
    pub fn finish(&mut self, report: &Report) -> io::Result<()> {
        self.card = Some(report.clone());

        self.write_report(report)
    }

    /// Writes a permanent report above the next live card.
    pub fn write_report(&mut self, report: &Report) -> io::Result<()> {
        let viewport = self.viewport();
        let is_live = self.is_live(viewport);

        self.clear()?;

        if !is_live {
            self.show_cursor()?;
        }

        let viewport = if is_live {
            viewport
        } else {
            Self::plain_viewport(viewport)
        };

        self.write_permanent(&self.report(report, viewport))?;

        if is_live {
            self.redraw()?;
        }

        Ok(())
    }

    /// Writes already-rendered text permanently above the next live card.
    ///
    /// The generic escape hatch a consumer uses for output the render engine has
    /// no `Element` for — a captured stdout line, a request trace it renders
    /// itself. The text is written as given and kept ordered with the live card.
    pub fn write_line(&mut self, text: &str) -> io::Result<()> {
        let viewport = self.viewport();
        let is_live = self.is_live(viewport);

        self.clear()?;
        if !is_live {
            self.show_cursor()?;
        }
        self.write_permanent(text)?;
        if !text.ends_with('\n') {
            self.write_permanent("\n")?;
        }
        if is_live {
            self.redraw()?;
        }

        Ok(())
    }

    /// Clears the region and restores the cursor before the owner exits.
    pub fn close(mut self) -> io::Result<()> {
        let cleared = self.clear();
        let cursor = self.show_cursor();

        cleared.and(cursor)
    }

    fn measuring_terminal(
        terminal: console::Term,
        viewport: Viewport,
        brand: Brand,
        ground_override: Option<&'static str>,
        attended: bool,
    ) -> Self {
        Self {
            terminal,
            viewport,
            brand,
            ground_override,
            attended,
            measures_viewport: true,
            card: None,
            rows: 0,
            cursor_hidden: false,
        }
    }

    #[cfg(test)]
    fn with_terminal(terminal: console::Term, viewport: Viewport, attended: bool) -> Self {
        Self {
            terminal,
            viewport,
            brand: viewport.theme.brand,
            ground_override: None,
            attended,
            measures_viewport: false,
            card: None,
            rows: 0,
            cursor_hidden: false,
        }
    }

    fn viewport(&self) -> Viewport {
        if self.measures_viewport {
            Viewport::of(Stream::Commentary, self.brand, self.ground_override)
        } else {
            self.viewport
        }
    }

    fn is_live(&self, viewport: Viewport) -> bool {
        self.attended && viewport.width.is_some_and(|width| width >= MIN_LIVE_WIDTH)
    }

    fn card_viewport(viewport: Viewport) -> Viewport {
        Viewport {
            width: viewport.width.map(|width| width.saturating_sub(1)),
            ..viewport
        }
    }

    fn plain_viewport(viewport: Viewport) -> Viewport {
        Viewport {
            color: false,
            width: None,
            ..viewport
        }
    }

    fn redraw(&mut self) -> io::Result<()> {
        let Some(card) = self.card.clone() else {
            return Ok(());
        };

        self.draw_card(&card, false)
    }

    fn draw_card(&mut self, report: &Report, append_when_not_live: bool) -> io::Result<()> {
        let viewport = self.viewport();

        self.clear()?;

        if !self.is_live(viewport) {
            self.show_cursor()?;

            if append_when_not_live {
                self.write_plain(&self.report(report, Self::plain_viewport(viewport)))?;
            }

            return Ok(());
        }

        let rendered = self.report(report, Self::card_viewport(viewport));

        if rendered.is_empty() {
            return self.show_cursor();
        }

        self.hide_cursor()?;
        self.terminal.write_str(&rendered)?;
        self.rows = rendered.lines().count();

        Ok(())
    }

    fn report(&self, report: &Report, viewport: Viewport) -> String {
        let elements = report
            .entries()
            .iter()
            .map(|(_, element)| element.clone())
            .collect::<Vec<_>>();

        human::render(&elements, viewport)
    }

    fn write_plain(&self, rendered: &str) -> io::Result<()> {
        self.terminal.write_str(rendered)
    }

    fn write_permanent(&self, rendered: &str) -> io::Result<()> {
        if rendered.is_empty() {
            return Ok(());
        }

        self.terminal.write_str(rendered)
    }

    fn clear(&mut self) -> io::Result<()> {
        if self.rows == 0 {
            return Ok(());
        }

        self.terminal.clear_last_lines(self.rows)?;
        self.rows = 0;

        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        if !self.cursor_hidden {
            self.terminal.hide_cursor()?;
            self.cursor_hidden = true;
        }

        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        if self.cursor_hidden {
            self.terminal.show_cursor()?;
            self.cursor_hidden = false;
        }

        Ok(())
    }
}

impl Drop for LiveRegion {
    fn drop(&mut self) {
        let _ = self.clear();
        let _ = self.show_cursor();
    }
}

/// Renders arbitrary bytes as one line of visible, non-cursor-moving text.
///
/// Captured child output can carry anything — control bytes, an escape that
/// clears the screen, invalid UTF-8. Written straight through, those move the
/// cursor or repaint the terminal the live card owns. Every non-printable byte
/// becomes a visible `\xNN`/`\n`/`\t` so a line of captured output can never
/// disturb the region drawing it.
///
/// # Examples
///
/// ```rust
/// use ripht_console::live::printable;
///
/// assert_eq!(printable(b"ok\t\x1b[2J\nnext"), r"ok\t\x1b[2J\nnext");
/// assert_eq!(printable(b"caf\xc3\xa9 \xff"), r"café \xff");
/// ```
pub fn printable(bytes: &[u8]) -> String {
    let mut escaped = String::with_capacity(bytes.len());
    let mut remaining = bytes;

    while !remaining.is_empty() {
        match std::str::from_utf8(remaining) {
            Ok(text) => {
                push_printable(&mut escaped, text);

                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                let (text, invalid) = remaining.split_at(valid);

                let text = std::str::from_utf8(text).expect("valid UTF-8 prefix");
                push_printable(&mut escaped, text);

                let invalid_length = error.error_len().unwrap_or(invalid.len());

                for byte in &invalid[..invalid_length] {
                    let _ = write!(escaped, r"\x{:02x}", *byte);
                }

                remaining = &invalid[invalid_length..];
            }
        }
    }

    escaped
}

fn push_printable(escaped: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '\n' => escaped.push_str(r"\n"),
            '\r' => escaped.push_str(r"\r"),
            '\t' => escaped.push_str(r"\t"),
            character if character.is_control() || character == '\u{7f}' => {
                let _ = write!(escaped, r"\x{:02x}", u32::from(character));
            }
            character => escaped.push(character),
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::{io::Read, os::unix::net::UnixStream};

    use super::*;
    use crate::element::{Element, Tone};
    use crate::theme::{Depth, Glyphs, Ground, Theme};

    fn viewport(width: usize) -> Viewport {
        Viewport {
            theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
            color: false,
            width: Some(width),
            height: None,
        }
    }

    fn report(text: &str) -> Report {
        Report::new().noting(Element::status(Tone::Info, text))
    }

    #[cfg(unix)]
    fn dashboard() -> Report {
        Report::new()
            .noting(Element::section("live server"))
            .noting(Element::status(Tone::Info, "generation: 2"))
            .noting(Element::status(Tone::Error, "5 current issues"))
    }

    #[test]
    #[cfg(unix)]
    fn a_live_card_clears_before_a_permanent_line_and_restores_the_cursor() {
        let (mut capture, terminal_side) = UnixStream::pair().expect("stream pair");
        let reader = terminal_side.try_clone().expect("terminal reader");
        let terminal = console::Term::read_write_pair(reader, terminal_side);

        {
            let mut region = LiveRegion::with_terminal(terminal, viewport(80), true);

            region
                .replace(&report("checking semantic diagnostics"))
                .expect("checking");
            region
                .write_report(&report("server stderr | ready"))
                .expect("server line");
            region
                .replace(&report("5 current issues"))
                .expect("findings");
            region.close().expect("close");
        }

        let mut bytes = String::new();
        capture
            .read_to_string(&mut bytes)
            .expect("captured terminal");

        assert!(bytes.starts_with("\u{1b}[?25l"));
        assert!(bytes.contains("checking semantic diagnostics"));
        assert!(bytes.contains("\u{1b}[1A\r\u{1b}[2K"), "{bytes:?}");
        assert!(bytes.contains("server stderr | ready"));
        assert!(bytes.contains("5 current issues"));
        assert_eq!(bytes.matches("checking semantic diagnostics").count(), 2);
        assert!(bytes.ends_with("\u{1b}[?25h"));
    }

    #[test]
    #[cfg(unix)]
    fn a_pipe_append_has_no_cursor_or_style_escapes() {
        let (mut capture, terminal_side) = UnixStream::pair().expect("stream pair");
        let reader = terminal_side.try_clone().expect("terminal reader");
        let terminal = console::Term::read_write_pair(reader, terminal_side);

        {
            let mut region = LiveRegion::with_terminal(
                terminal,
                Viewport {
                    color: true,
                    ..viewport(80)
                },
                false,
            );

            region
                .replace(&report("checking semantic diagnostics"))
                .expect("checking");
            region
                .write_report(&report("5 current issues"))
                .expect("findings");
            region.close().expect("close");
        }

        let mut bytes = String::new();
        capture
            .read_to_string(&mut bytes)
            .expect("captured terminal");

        assert!(bytes.contains("checking semantic diagnostics"));
        assert!(bytes.contains("5 current issues"));
        assert_eq!(bytes.matches("checking semantic diagnostics").count(), 1);
        assert!(!bytes.contains('\u{1b}'));
    }

    #[test]
    #[cfg(unix)]
    fn a_composed_card_restores_metadata_before_diagnostics_after_a_server_line() {
        let (mut capture, terminal_side) = UnixStream::pair().expect("stream pair");
        let reader = terminal_side.try_clone().expect("terminal reader");
        let terminal = console::Term::read_write_pair(reader, terminal_side);

        {
            let mut region = LiveRegion::with_terminal(terminal, viewport(80), true);

            region.replace(&dashboard()).expect("dashboard");
            region
                .write_report(&report("server stderr | ready"))
                .expect("server line");
            region.close().expect("close");
        }

        let mut bytes = String::new();
        capture
            .read_to_string(&mut bytes)
            .expect("captured terminal");

        let generations = bytes.match_indices("generation: 2").collect::<Vec<_>>();
        let diagnostics = bytes.match_indices("5 current issues").collect::<Vec<_>>();
        let server = bytes.find("server stderr | ready").expect("server line");

        assert_eq!(generations.len(), 2);
        assert_eq!(diagnostics.len(), 2);
        assert!(generations[0].0 < diagnostics[0].0);
        assert!(diagnostics[0].0 < server);
        assert!(server < generations[1].0);
        assert!(generations[1].0 < diagnostics[1].0);
    }

    #[test]
    #[cfg(unix)]
    fn a_captured_line_stays_permanent_and_redraws_the_live_card() {
        let (mut capture, terminal_side) = UnixStream::pair().expect("stream pair");
        let reader = terminal_side.try_clone().expect("terminal reader");
        let terminal = console::Term::read_write_pair(reader, terminal_side);

        {
            let mut region = LiveRegion::with_terminal(terminal, viewport(80), true);
            region.replace(&dashboard()).expect("dashboard");
            region
                .write_line(&printable(b"worker stderr | ready"))
                .expect("line");
            region.close().expect("close");
        }

        let mut bytes = String::new();
        capture
            .read_to_string(&mut bytes)
            .expect("captured terminal");

        assert!(bytes.contains("worker stderr | ready"));
        assert_eq!(bytes.matches("generation: 2").count(), 2);
    }

    #[test]
    #[cfg(unix)]
    fn a_composed_card_appends_once_when_the_commentary_stream_is_piped() {
        let (mut capture, terminal_side) = UnixStream::pair().expect("stream pair");
        let reader = terminal_side.try_clone().expect("terminal reader");
        let terminal = console::Term::read_write_pair(reader, terminal_side);

        {
            let mut region = LiveRegion::with_terminal(terminal, viewport(80), false);

            region.replace(&dashboard()).expect("dashboard");
            region
                .write_report(&report("server stderr | ready"))
                .expect("server line");
            region.close().expect("close");
        }

        let mut bytes = String::new();
        capture
            .read_to_string(&mut bytes)
            .expect("captured terminal");

        assert_eq!(bytes.matches("generation: 2").count(), 1);
        assert_eq!(bytes.matches("5 current issues").count(), 1);
        assert!(bytes.contains("server stderr | ready"));
        assert!(!bytes.contains('\u{1b}'));
    }

    #[test]
    fn malformed_bytes_are_lossless_visible_text() {
        assert_eq!(printable(b"caf\xc3\xa9 \xff\x1b[2J"), r"café \xff\x1b[2J");
    }

    #[test]
    fn control_bytes_are_visible_text() {
        assert_eq!(
            printable("server stderr | \u{1b}[2J\nnext\tcolumn".as_bytes()),
            r"server stderr | \x1b[2J\nnext\tcolumn"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_final_report_stays_durable_after_close_clears_the_live_card() {
        let (mut capture, terminal_side) = UnixStream::pair().expect("stream pair");
        let reader = terminal_side.try_clone().expect("terminal reader");
        let terminal = console::Term::read_write_pair(reader, terminal_side);

        {
            let mut region = LiveRegion::with_terminal(terminal, viewport(80), true);

            region.replace(&dashboard()).expect("dashboard");
            region.finish(&report("stopped")).expect("final report");
            region.close().expect("close");
        }

        let mut bytes = String::new();
        capture
            .read_to_string(&mut bytes)
            .expect("captured terminal");

        assert!(bytes.contains("stopped"));
        assert_eq!(bytes.matches("stopped").count(), 2);
        assert!(bytes.ends_with("\u{1b}[?25h"));
    }

    #[test]
    #[cfg(unix)]
    fn a_final_report_appends_once_when_the_commentary_stream_is_piped() {
        let (mut capture, terminal_side) = UnixStream::pair().expect("stream pair");
        let reader = terminal_side.try_clone().expect("terminal reader");
        let terminal = console::Term::read_write_pair(reader, terminal_side);

        {
            let mut region = LiveRegion::with_terminal(terminal, viewport(80), false);

            region.replace(&dashboard()).expect("dashboard");
            region.finish(&report("stopped")).expect("final report");
            region.close().expect("close");
        }

        let mut bytes = String::new();
        capture
            .read_to_string(&mut bytes)
            .expect("captured terminal");

        assert_eq!(bytes.matches("generation: 2").count(), 1);
        assert_eq!(bytes.matches("stopped").count(), 1);
        assert!(!bytes.contains('\u{1b}'));
    }

    #[test]
    fn a_live_card_leaves_one_column_for_the_terminal_cursor() {
        let region =
            LiveRegion::with_terminal(console::Term::buffered_stderr(), viewport(20), true);
        let rendered = region.report(
            &report("a diagnostic message that must wrap before the final terminal column"),
            LiveRegion::card_viewport(region.viewport()),
        );

        assert!(
            rendered
                .lines()
                .all(|line| { unicode_width::UnicodeWidthStr::width(line) < 20 })
        );
    }
}
