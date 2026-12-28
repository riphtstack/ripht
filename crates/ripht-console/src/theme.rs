//! **Most of this is fixed by the terminal, and the palette is built to fit
//! inside that constraint.** Red, yellow, green and blue already mean error,
//! warning, success and information to anyone who has used a shell, so the
//! palette splits in two:
//!
//! - **Semantics are never branded.** Success is green, a warning yellow, an
//!   error red, a note blue. A reader never has to learn a tool's colors.
//! - **The brand lives in the chrome** — the rule down the left, headings, and
//!   the mark glyphs — and is injected as a [`Brand`](crate::theme::Brand),
//!   never hardcoded here.
//!
//! Nothing here sets a background or a body color. A terminal's foreground is
//! the reader's choice, and a tool that overrides it is unreadable on half the
//! terminals in the world.

use std::ffi::{OsStr, OsString};

use anstyle::{AnsiColor, Color, RgbColor, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The neutral gray that carries offered-not-asserted detail on a dark ground.
const MUTED: RgbColor = RgbColor(0x88, 0x88, 0x88);
/// The same weight, one step darker, for a light ground.
const MUTED_DARK: RgbColor = RgbColor(0x6E, 0x6E, 0x6E);
/// The xterm-256 gray nearest [`MUTED`] on a dark ground.
const MUTED_INDEXED_DARK: u8 = 244;
/// The xterm-256 gray nearest [`MUTED_DARK`] on a light ground.
const MUTED_INDEXED_LIGHT: u8 = 242;
/// The largest accepted Unicode brand glyph, in UTF-8 bytes.
///
/// A Unicode mark is one printable, one-column grapheme within this byte bound. Its ASCII fallback is
/// exactly one printable ASCII byte.
pub const MAX_BRAND_GLYPH_BYTES: usize = 32;

/// One rung of the chrome ladder, before a color is picked for a ground.
///
/// Named rather than passed as a color so the brand tables stay legible and a
/// rung added without an entry is a compile error rather than a silent
/// catch-all.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ink {
    /// The rule down the left of a block — the quietest brand rung.
    Rule,
    /// Headings and the names in a fact block.
    Mark,
    /// Whatever is happening right now — the brightest brand rung.
    Accent,
}

impl Ink {
    /// Position of this rung in a [`Brand`]'s rung arrays.
    fn index(self) -> usize {
        match self {
            Self::Rule => 0,
            Self::Mark => 1,
            Self::Accent => 2,
        }
    }
}

/// An injected brand: the accent ladder and the mark glyphs a tool renders its
/// chrome with.
///
/// A tool supplies one of these; this crate holds no product identity of its
/// own. The ladder is three rungs — [`Ink::Rule`], [`Ink::Mark`],
/// [`Ink::Accent`] — given per ground and per color depth. The gray used for
/// muted detail, the dim/bold fallback at low depth, and the conventional
/// semantic colors are universal and are not part of a brand.
///
/// # Examples
///
/// Override only the fields your tool wants to customize, keeping the neutral
/// defaults for everything else:
///
/// ```rust
/// use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
///
/// let brand = Brand {
///     success: ("\u{2714}", "+"),
///     chevron: ("\u{25b8}", ">"),
///     ..Brand::default()
/// };
///
/// let unicode = Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, brand);
/// let ascii = Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, brand);
///
/// assert_eq!(unicode.success_glyph(), "\u{2714}");
/// assert_eq!(ascii.success_glyph(), "+");
/// // Semantic colors stay engine-owned regardless of brand.
/// assert_eq!(unicode.success(), Theme::default().success());
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Brand {
    /// Full-depth RGB for `[Rule, Mark, Accent]` on a dark ground.
    pub dark_rgb: [RgbColor; 3],
    /// Full-depth RGB for `[Rule, Mark, Accent]` on a light ground.
    pub light_rgb: [RgbColor; 3],
    /// xterm-256 indices for `[Rule, Mark, Accent]` on a dark ground.
    pub dark_indexed: [u8; 3],
    /// xterm-256 indices for `[Rule, Mark, Accent]` on a light ground.
    pub light_indexed: [u8; 3],
    /// The mark's primary glyph, as `(unicode, ascii)`.
    pub wedge: (&'static str, &'static str),
    /// The mark's directional glyph, as `(unicode, ascii)`.
    pub chevron: (&'static str, &'static str),
    /// The mark's finished-well glyph, as `(unicode, ascii)`.
    pub star: (&'static str, &'static str),
    /// The finished-well marker, as `(unicode, ascii)`. Brand-supplied so a tool can
    /// use its own tick; the semantic *color* (green) stays engine-owned.
    pub success: (&'static str, &'static str),
    /// The run-stopped marker, as `(unicode, ascii)`. Color (red) engine-owned.
    pub error: (&'static str, &'static str),
    /// The should-not-be-ignored marker, as `(unicode, ascii)`. Color (yellow) engine-owned.
    pub warn: (&'static str, &'static str),
    /// The not-a-verdict marker, as `(unicode, ascii)`. Color (blue) engine-owned.
    pub info: (&'static str, &'static str),
    /// The interactive-prompt marker a prompt draws beside its question, as `(unicode, ascii)`.
    pub prompt: (&'static str, &'static str),
    /// The insertion-point glyph a prompt draws, as `(unicode, ascii)`.
    pub cursor: (&'static str, &'static str),
}

impl Default for Brand {
    /// A neutral teal accent, distinct from the reserved four semantic colors.
    ///
    /// It is a usable placeholder, not an identity: a tool is expected to
    /// replace it with its own accent and mark.
    fn default() -> Self {
        Self {
            dark_rgb: [
                RgbColor(0x2F, 0x6E, 0x78),
                RgbColor(0x3C, 0x9A, 0xA8),
                RgbColor(0x5F, 0xC8, 0xD6),
            ],
            light_rgb: [
                RgbColor(0x2F, 0x6E, 0x78),
                RgbColor(0x1F, 0x5B, 0x64),
                RgbColor(0x14, 0x42, 0x49),
            ],
            dark_indexed: [30, 37, 80],
            light_indexed: [30, 23, 24],
            wedge: ("\u{25bc}", "v"),
            chevron: ("\u{25b8}", ">"),
            star: ("\u{2726}", "*"),
            // The semantic markers default to the engine's own set (success reuses the
            // star); a brand overrides any of them, never the colors.
            success: ("\u{2726}", "*"),
            error: ("\u{2715}", "x"),
            warn: ("\u{25b2}", "!"),
            info: ("\u{2022}", "-"),
            prompt: ("\u{25b8}", ">"),
            cursor: ("\u{2588}", "_"),
        }
    }
}

/// How much color depth the terminal supports.
///
/// The ladder stops one rung early: at sixteen colors, a brand accent can only
/// become one of the reserved four, so the chrome drops color at that rung and
/// keeps emphasis through dim and bold instead.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Depth {
    /// Twenty-four bit. The brand renders exactly.
    #[default]
    Full,
    /// Two hundred and fifty-six. The brand renders closely.
    Indexed,
    /// Sixteen or fewer, and the floor when the terminal reports nothing
    /// useful. Chrome drops to dim; semantics still work.
    Basic,
}

/// Whether the terminal can draw the mark's own glyphs.
///
/// Kept independent of color: a monochrome terminal may well be UTF-8, and a
/// colorful one may not be.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Glyphs {
    /// The terminal can draw the Unicode glyph set.
    #[default]
    Unicode,
    /// The terminal is limited to ASCII fallbacks.
    Ascii,
}

/// Which way the terminal's own background runs.
///
/// Independent of color depth, because the two do not travel together.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Ground {
    /// A dark background — the safe floor when nothing narrows it.
    #[default]
    Dark,
    /// A light background.
    Light,
}

/// The palette and the glyph set, resolved for one terminal.
///
/// Construct a theme from the live terminal with [`Theme::detect`], or pin an
/// explicit [`Depth`], [`Glyphs`], and [`Ground`] with [`Theme::new`] for
/// deterministic output and tests.
///
/// # Examples
///
/// ```rust
/// use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
///
/// let full = Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, Brand::default());
/// let basic = Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default());
///
/// assert_eq!(full.ellipsis(), "\u{2026}");
/// assert_eq!(basic.ellipsis(), "...");
/// // Body text always leaves the user's terminal foreground untouched.
/// assert!(full.body().get_fg_color().is_none());
/// // Basic depth drops chrome colors rather than colliding with semantic colors.
/// assert!(basic.accent().get_fg_color().is_none());
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Theme {
    /// The resolved color depth.
    pub depth: Depth,
    /// The resolved glyph set.
    pub glyphs: Glyphs,
    /// The resolved background direction.
    pub ground: Ground,
    /// The injected brand carried into the chrome.
    pub brand: Brand,
}

impl Theme {
    /// Builds a theme for a fixed terminal — used by layout and palette tests
    /// that need a known terminal rather than the runner's.
    pub fn new(depth: Depth, glyphs: Glyphs, ground: Ground, brand: Brand) -> Self {
        Self {
            depth,
            glyphs,
            ground,
            brand,
        }
    }

    /// Reads what the terminal reports and resolves depth, glyphs, and ground.
    ///
    /// `ground_override` names an environment variable a tool honors for an
    /// explicit `light`/`dark` choice (for example `"RIPHT_THEME"`); pass
    /// `None` to consult only the terminal's own `COLORFGBG` report. Whether
    /// color is wanted at all is left to `anstream` at the surface, using the
    /// same `anstyle_query` signals read here, so the two cannot disagree.
    pub fn detect(brand: Brand, ground_override: Option<&str>) -> Self {
        Self {
            depth: detect_depth(),
            glyphs: detect_glyphs(),
            ground: detect_ground(ground_override),
            brand,
        }
    }

    // -- chrome: the injected brand, never one of the reserved four ----------

    /// The rule down the left of a block.
    pub fn rule(self) -> Style {
        self.brand_style(Ink::Rule)
    }

    /// Headings, and the names in a fact block.
    pub fn mark(self) -> Style {
        self.brand_style(Ink::Mark)
    }

    /// Whatever is happening right now.
    pub fn accent(self) -> Style {
        self.brand_style(Ink::Accent)
    }

    /// Detail offered rather than asserted: paths, timings, counts.
    pub fn muted(self) -> Style {
        match self.depth {
            Depth::Full => Style::new().fg_color(Some(Color::Rgb(match self.ground {
                Ground::Dark => MUTED,
                Ground::Light => MUTED_DARK,
            }))),
            Depth::Indexed => Style::new().fg_color(Some(Color::Ansi256(
                match self.ground {
                    Ground::Dark => MUTED_INDEXED_DARK,
                    Ground::Light => MUTED_INDEXED_LIGHT,
                }
                .into(),
            ))),
            Depth::Basic => Style::new().dimmed(),
        }
    }

    /// The reader's own foreground, deliberately unset.
    pub fn body(self) -> Style {
        Style::new()
    }

    // -- semantics: conventional at every depth ------------------------------

    /// Something finished well.
    pub fn success(self) -> Style {
        Style::new().fg_color(Some(Color::Ansi(AnsiColor::Green)))
    }

    /// A note that is not a verdict.
    pub fn info(self) -> Style {
        Style::new().fg_color(Some(Color::Ansi(AnsiColor::Blue)))
    }

    /// Something that did not stop the run but should not be ignored.
    pub fn warn(self) -> Style {
        Style::new().fg_color(Some(Color::Ansi(AnsiColor::Yellow)))
    }

    /// Something that stopped the run.
    pub fn error(self) -> Style {
        Style::new().fg_color(Some(Color::Ansi(AnsiColor::Red)))
    }

    // -- glyphs --------------------------------------------------------------

    /// The mark's primary glyph.
    pub fn wedge(self) -> &'static str {
        self.brand_pick(self.brand.wedge)
    }

    /// The mark's directional glyph.
    pub fn chevron(self) -> &'static str {
        self.brand_pick(self.brand.chevron)
    }

    /// The mark's finished-well glyph.
    pub fn star(self) -> &'static str {
        self.brand_pick(self.brand.star)
    }

    /// The vertical rule glyph.
    pub fn rule_glyph(self) -> &'static str {
        self.glyph("\u{2502}", "|")
    }

    /// A subordinate line under the thing that names it.
    pub fn child_glyph(self) -> &'static str {
        self.glyph("\u{2514}\u{2500}", "`-")
    }

    /// The line that separates one stacked record from the next.
    pub fn divider(self) -> &'static str {
        self.glyph("\u{2500}", "-")
    }

    /// What stands in for the part that is not being shown.
    pub fn ellipsis(self) -> &'static str {
        self.glyph("\u{2026}", "...")
    }

    /// What stands in for each character of a masked (password) input. Engine-fixed like the
    /// box-drawing glyphs — obscuring a secret is universal, not a brand decision.
    pub fn mask_glyph(self) -> &'static str {
        self.glyph("\u{2022}", "*")
    }

    /// Something finished, and finished well. Brand-supplied (defaults to the star).
    pub fn success_glyph(self) -> &'static str {
        self.brand_pick(self.brand.success)
    }

    /// Something worth saying that is not a verdict. Brand-supplied.
    pub fn info_glyph(self) -> &'static str {
        self.brand_pick(self.brand.info)
    }

    /// Something that has not stopped the run, but should not be ignored. Brand-supplied.
    pub fn warn_glyph(self) -> &'static str {
        self.brand_pick(self.brand.warn)
    }

    /// Something that stopped the run. Brand-supplied.
    pub fn error_glyph(self) -> &'static str {
        self.brand_pick(self.brand.error)
    }

    /// The marker a prompt draws beside its question. Brand-supplied.
    pub fn prompt_glyph(self) -> &'static str {
        self.brand_pick(self.brand.prompt)
    }

    /// The insertion-point glyph a prompt draws. Brand-supplied.
    pub fn cursor_glyph(self) -> &'static str {
        self.brand_pick(self.brand.cursor)
    }

    fn glyph(self, unicode: &'static str, ascii: &'static str) -> &'static str {
        self.pick((unicode, ascii))
    }

    fn pick(self, glyph: (&'static str, &'static str)) -> &'static str {
        match self.glyphs {
            Glyphs::Unicode => glyph.0,
            Glyphs::Ascii => glyph.1,
        }
    }

    /// Selects and validates a caller-supplied mark without changing engine-owned glyph selection.
    fn brand_pick(self, glyph: (&'static str, &'static str)) -> &'static str {
        let selected = self.pick(glyph);
        if is_valid_brand_glyph(selected, self.glyphs) {
            selected
        } else {
            "?"
        }
    }

    /// A brand color, or the dim/bold fallback used when the terminal cannot
    /// render it.
    fn brand_style(self, ink: Ink) -> Style {
        let rung = ink.index();
        match self.depth {
            Depth::Full => {
                let rgb = match self.ground {
                    Ground::Dark => self.brand.dark_rgb[rung],
                    Ground::Light => self.brand.light_rgb[rung],
                };
                Style::new().fg_color(Some(Color::Rgb(rgb)))
            }
            Depth::Indexed => {
                let index = match self.ground {
                    Ground::Dark => self.brand.dark_indexed[rung],
                    Ground::Light => self.brand.light_indexed[rung],
                };
                Style::new().fg_color(Some(Color::Ansi256(index.into())))
            }
            // Deliberately not a color. See the note on `Depth`.
            Depth::Basic => match ink {
                Ink::Rule => Style::new().dimmed(),
                Ink::Mark | Ink::Accent => Style::new().bold(),
            },
        }
    }
}

/// Whether a caller-supplied mark is one printable, one-column glyph for its selected glyph set.
pub(crate) fn is_valid_brand_glyph(text: &str, glyphs: Glyphs) -> bool {
    match glyphs {
        Glyphs::Ascii => matches!(text.as_bytes(), [0x21..=0x7e]),
        Glyphs::Unicode => {
            if text.is_empty() || text.len() > MAX_BRAND_GLYPH_BYTES {
                return false;
            }
            if text
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
            {
                return false;
            }

            let mut graphemes = text.graphemes(true);
            graphemes.next() == Some(text) && graphemes.next().is_none() && text.width() == 1
        }
    }
}

/// How much color depth the terminal supports — only *how much*; whether color
/// is enabled at all is `anstream`'s decision at the surface.
fn detect_depth() -> Depth {
    depth_from(
        anstyle_query::term_supports_color(),
        anstyle_query::clicolor_force(),
        std::env::var_os("COLORTERM"),
        std::env::var_os("TERM"),
    )
}

/// The rungs, determined from what the terminal reports. Separated from reading
/// the environment so it is tested by passing values rather than by mutating
/// the process environment, which races the C library that reads it too.
pub(crate) fn depth_from(
    supports_color: bool,
    forced: bool,
    colorterm: Option<OsString>,
    term: Option<OsString>,
) -> Depth {
    if !supports_color && !forced {
        return Depth::Basic;
    }

    if is_truecolor(colorterm.as_deref()) {
        return Depth::Full;
    }

    let term = term
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();

    if term.contains("direct") {
        Depth::Full
    } else if term.contains("256") {
        Depth::Indexed
    } else {
        Depth::Basic
    }
}

/// Whether the terminal reports twenty-four bit color, compared without case.
fn is_truecolor(declared: Option<&OsStr>) -> bool {
    let Some(declared) = declared else {
        return false;
    };
    let declared = declared.to_string_lossy().to_ascii_lowercase();

    declared == "truecolor" || declared == "24bit"
}

/// Which way the terminal's background runs. An explicit declaration outranks
/// `COLORFGBG`, which goes stale the moment the reader switches theme.
fn detect_ground(ground_override: Option<&str>) -> Ground {
    ground_from(
        ground_override.and_then(std::env::var_os),
        std::env::var_os("COLORFGBG"),
    )
}

pub(crate) fn ground_from(declared: Option<OsString>, colorfgbg: Option<OsString>) -> Ground {
    if let Some(declared) = declared {
        let declared = declared.to_string_lossy().trim().to_ascii_lowercase();

        match declared.as_str() {
            "light" => return Ground::Light,
            "dark" => return Ground::Dark,
            _ => {}
        }
    }

    let Some(colorfgbg) = colorfgbg else {
        return Ground::Dark;
    };
    let colorfgbg = colorfgbg.to_string_lossy().into_owned();

    // Foreground first, background last, with an optional middle field:
    // `15;0`, `0;15`, `12;default;7`. Only the background is read here.
    let Some(background) = colorfgbg.rsplit(';').next() else {
        return Ground::Dark;
    };

    match background.trim().parse::<u8>() {
        Ok(0..=6 | 8) => Ground::Dark,
        Ok(7 | 9..=15) => Ground::Light,
        _ => Ground::Dark,
    }
}

fn detect_glyphs() -> Glyphs {
    glyphs_from(
        ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .map(|name| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())),
    )
}

/// The glyph set a locale declares: the first non-empty of `LC_ALL`, `LC_CTYPE`, `LANG`, in that
/// order. Split from reading the environment so a caller can supply the values it already holds.
pub(crate) fn glyphs_from(locale: impl IntoIterator<Item = Option<String>>) -> Glyphs {
    let declared = locale.into_iter().flatten().find(|value| !value.is_empty());

    match declared {
        Some(value) if value.to_ascii_uppercase().contains("UTF") => Glyphs::Unicode,
        None => Glyphs::Unicode,
        Some(_) => Glyphs::Ascii,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depth(term: Option<&str>, colorterm: Option<&str>) -> Depth {
        depth_from(
            term.is_some_and(|term| term != "dumb"),
            false,
            colorterm.map(OsString::from),
            term.map(OsString::from),
        )
    }

    #[test]
    fn a_sixteen_color_terminal_reaches_the_basic_rung() {
        for term in ["xterm", "vt100", "linux", "ansi", "screen"] {
            assert_eq!(depth(Some(term), None), Depth::Basic, "TERM={term}");
        }
    }

    #[test]
    fn a_two_hundred_and_fifty_six_color_terminal_reaches_the_indexed_rung() {
        for term in ["xterm-256color", "screen-256color", "putty-256color"] {
            assert_eq!(depth(Some(term), None), Depth::Indexed, "TERM={term}");
        }
    }

    #[test]
    fn a_direct_color_terminal_reaches_the_full_rung() {
        for term in ["xterm-direct", "xterm-direct2", "screen.xterm-direct"] {
            assert_eq!(depth(Some(term), None), Depth::Full, "TERM={term}");
        }
    }

    #[test]
    fn the_truecolor_claim_is_read_whatever_its_case() {
        for declared in ["truecolor", "TrueColor", "TRUECOLOR", "24bit", "24BIT"] {
            assert_eq!(depth(Some("xterm"), Some(declared)), Depth::Full);
        }
    }

    #[test]
    fn a_terminal_reporting_no_color_takes_the_floor() {
        assert_eq!(depth(Some("dumb"), Some("truecolor")), Depth::Basic);
        assert_eq!(depth(None, Some("truecolor")), Depth::Basic);
    }

    #[test]
    fn forced_color_believes_the_terminals_own_claim() {
        assert_eq!(
            depth_from(false, true, Some(OsString::from("truecolor")), None),
            Depth::Full,
        );
        assert_eq!(
            depth_from(false, true, None, Some(OsString::from("xterm-256color"))),
            Depth::Indexed,
        );
    }

    fn ground(declared: Option<&str>, colorfgbg: Option<&str>) -> Ground {
        ground_from(declared.map(OsString::from), colorfgbg.map(OsString::from))
    }

    #[test]
    fn a_declaration_outranks_the_terminals_claim() {
        assert_eq!(ground(Some("light"), Some("15;0")), Ground::Light);
        assert_eq!(ground(Some("dark"), Some("0;15")), Ground::Dark);
    }

    #[test]
    fn a_light_background_is_read_from_the_last_field() {
        for claim in ["0;15", "0;7", "0;default;15", "12;default;7"] {
            assert_eq!(ground(None, Some(claim)), Ground::Light, "{claim}");
        }
    }

    #[test]
    fn an_unreadable_claim_takes_the_dark_floor() {
        for claim in [None, Some(""), Some("15;default"), Some("nonsense")] {
            assert_eq!(ground(None, claim), Ground::Dark, "{claim:?}");
        }
    }

    /// Body text is the reader's own foreground; overriding it makes the tool
    /// unreadable on a background the palette did not anticipate.
    #[test]
    fn body_text_keeps_the_readers_own_color() {
        assert!(Theme::default().body().get_fg_color().is_none());
    }

    /// Prominence has to climb in the same order whichever way the terminal
    /// runs, or a heading reads as quieter than the rule beside it.
    #[test]
    fn the_ladder_keeps_its_order_on_both_grounds() {
        let brand = Brand::default();
        for ground in [Ground::Dark, Ground::Light] {
            for depth in [Depth::Full, Depth::Indexed] {
                let theme = Theme::new(depth, Glyphs::Unicode, ground, brand);
                let rungs = [
                    theme.rule().get_fg_color(),
                    theme.mark().get_fg_color(),
                    theme.accent().get_fg_color(),
                ];
                for (index, rung) in rungs.iter().enumerate() {
                    assert!(
                        !rungs[index + 1..].contains(rung),
                        "{ground:?}/{depth:?} rung {index} repeats another",
                    );
                }
            }
        }
    }

    /// At the basic rung the chrome has dropped its color, so a ground cannot
    /// change it and an accent never lands on a reserved semantic color.
    #[test]
    fn the_basic_rung_drops_color_regardless_of_ground() {
        let dark = Theme::new(
            Depth::Basic,
            Glyphs::Unicode,
            Ground::Dark,
            Brand::default(),
        );
        let light = Theme::new(
            Depth::Basic,
            Glyphs::Unicode,
            Ground::Light,
            Brand::default(),
        );

        assert_eq!(dark.mark(), light.mark());
        assert!(dark.mark().get_fg_color().is_none());
        assert!(dark.rule().get_fg_color().is_none());
    }

    /// A reader who configured their own palette can still expect green to mean
    /// success, whichever way the ground runs.
    #[test]
    fn semantics_do_not_move_with_the_ground() {
        let dark = Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, Brand::default());
        let light = Theme::new(
            Depth::Full,
            Glyphs::Unicode,
            Ground::Light,
            Brand::default(),
        );

        assert_eq!(dark.success(), light.success());
        assert_eq!(dark.error(), light.error());
    }

    /// The glyph set follows the resolved [`Glyphs`], and an injected mark is
    /// what a caller gets back.
    #[test]
    fn glyphs_degrade_to_ascii_together() {
        let brand = Brand::default();
        let unicode = Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, brand);
        let ascii = Theme::new(Depth::Full, Glyphs::Ascii, Ground::Dark, brand);

        assert_eq!(unicode.wedge(), brand.wedge.0);
        assert_eq!(ascii.wedge(), brand.wedge.1);
        assert_eq!(ascii.ellipsis(), "...");
    }

    /// The semantic marker GLYPHS are brand-supplied: a tool can substitute its own
    /// success/error/warn/info/prompt/cursor without touching the engine.
    #[test]
    fn a_brand_supplies_the_semantic_marker_glyphs() {
        let branded = Brand {
            success: ("\u{2714}", "+"),
            error: ("\u{2718}", "x"),
            ..Brand::default()
        };
        let theme = Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, branded);

        assert_eq!(theme.success_glyph(), "\u{2714}");
        assert_eq!(theme.error_glyph(), "\u{2718}");
        // The ones not overridden fall back to the engine defaults.
        assert_eq!(theme.warn_glyph(), Brand::default().warn.0);
        assert_eq!(theme.prompt_glyph(), Brand::default().prompt.0);
    }

    /// A brand changes glyphs, never the conventional semantic COLORS: green stays
    /// success, red stays error, whatever marker a brand draws them with.
    #[test]
    fn a_brand_never_moves_the_semantic_colors() {
        let branded = Brand {
            success: ("\u{2714}", "+"),
            ..Brand::default()
        };
        let theme = Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, branded);

        assert_eq!(theme.success(), Theme::default().success());
        assert_eq!(theme.error(), Theme::default().error());
    }

    /// The default brand draws the engine's own marker glyphs, and success reuses the star.
    #[test]
    fn the_default_brand_draws_the_engine_glyphs() {
        let theme = Theme::new(Depth::Full, Glyphs::Unicode, Ground::Dark, Brand::default());

        assert_eq!(theme.success_glyph(), theme.star());
        assert_eq!(theme.info_glyph(), "\u{2022}");
        assert_eq!(theme.warn_glyph(), "\u{25b2}");
        assert_eq!(theme.error_glyph(), "\u{2715}");
    }

    #[test]
    fn invalid_brand_marks_fall_back_without_changing_engine_glyphs() {
        for invalid in ["", " ", "\n", "ab", "界"] {
            let theme = Theme::new(
                Depth::Full,
                Glyphs::Unicode,
                Ground::Dark,
                Brand {
                    wedge: (invalid, "v"),
                    ..Brand::default()
                },
            );
            assert_eq!(theme.wedge(), "?", "{invalid:?}");
        }

        let combining = Theme::new(
            Depth::Full,
            Glyphs::Unicode,
            Ground::Dark,
            Brand {
                wedge: ("e\u{301}", "v"),
                ..Brand::default()
            },
        );
        assert_eq!(combining.wedge(), "e\u{301}");

        let ascii = Theme::new(
            Depth::Full,
            Glyphs::Ascii,
            Ground::Dark,
            Brand {
                wedge: ("v", "OK"),
                ..Brand::default()
            },
        );
        assert_eq!(ascii.wedge(), "?");
        assert_eq!(ascii.ellipsis(), "...");
    }

    #[test]
    fn a_unicode_brand_mark_respects_the_utf8_byte_limit() {
        let within = format!("e{}", "\u{301}".repeat(15));
        let over = format!("e{}", "\u{301}".repeat(16));

        assert_eq!(within.len(), 31);
        assert!(is_valid_brand_glyph(&within, Glyphs::Unicode));
        assert_eq!(over.len(), MAX_BRAND_GLYPH_BYTES + 1);
        assert!(!is_valid_brand_glyph(&over, Glyphs::Unicode));
    }
}
