#![warn(missing_docs)]

//! Themed terminal rendering for Ripht-built tools.
//!
//! One rule sits under all of it: **a command produces a value, and exactly one
//! place turns that value into bytes.** A command states what it needs to say;
//! this crate decides whether that becomes styled text on a terminal, plain
//! text down a pipe, or a versioned JSON document. There is never a second code
//! path per command — duplicated paths let a command disagree with itself about
//! `--json`, about color, and about which stream an answer belongs on.
//!
//! # Two tiers
//!
//! [`ripht_terminal`] sits below this crate and reports raw terminal facts
//! (is-a-tty, size, color capability, events, raw mode). `ripht-console` builds
//! the *product-facing* layer on top: a resolved [`Theme`](theme::Theme), a
//! small content model, a pure renderer, and one byte-writing surface.
//!
//! # Quick start
//!
//! Build [`Element`](element::Element) values describing your output, pair them
//! with a [`Viewport`](terminal::Viewport), and pass both to [`human::render`]:
//!
//! ```rust
//! use ripht_console::element::{Element, Tone, facts};
//! use ripht_console::human;
//! use ripht_console::terminal::Viewport;
//! use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
//!
//! let elements = vec![
//!     Element::title("Runtime check"),
//!     facts(None, [("php", "8.5"), ("extensions", "12")]),
//!     Element::status(Tone::Success, "ready"),
//! ];
//!
//! let viewport = Viewport {
//!     theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
//!     color: false,
//!     width: Some(60),
//!     height: None,
//! };
//!
//! let rendered = human::render(&elements, viewport);
//! assert!(rendered.contains("Runtime check"));
//! assert!(rendered.contains("ready"));
//! ```
//!
//! # Brand is injected, never hardcoded
//!
//! Semantics are fixed and conventional — success is green, a warning yellow,
//! an error red, a note blue — because a reader should never have to learn a
//! tool's colors. The *brand* lives only in the chrome (the rule down the left,
//! headings, the mark glyphs) and is supplied by the consumer as a
//! [`Brand`](theme::Brand). This crate ships a neutral default brand and holds
//! no product identity of its own, so both a Ripht CLI and any other Ripht-built
//! tool inject their own accent and mark without forking the renderer.
//!
//! Body text is never repainted: a terminal's foreground is the reader's choice.
//!
//! # Resource limits
//!
//! Render wire v3 accepts layout gaps through [`element::MAX_GAP`], tree depths through
//! [`element::MAX_TREE_DEPTH`], and layout nesting through [`element::MAX_LAYOUT_DEPTH`]. Brand
//! Unicode marks are one printable, one-column grapheme through
//! [`theme::MAX_BRAND_GLYPH_BYTES`]; ASCII marks are one printable byte. The wire refuses values over
//! those limits. Direct Rust rendering clamps gaps and tree indentation and draws a diagnostic for
//! excessive layout nesting.

/// Content model for headings, facts, tables, statuses, layouts, and interactive widgets.
pub mod element;
/// Thread-safe terminal facts resolved from an explicit snapshot of environment variables.
pub mod facts;
/// Styling for parser-generated command help screens.
pub mod help;
/// Pure renderer turning [`element::Element`] trees into styled or plain text.
pub mod human;
/// Schema-stamped JSON document assembly for `--json` command output.
pub mod json;
mod layout;
/// Replaceable live status card on a commentary terminal, with pipe-safe fallback.
pub mod live;
/// Command reports, verbosity (`Detail`), output mode (`Mode`), and stdout/stderr stream split.
pub mod report;
/// Stable schema name and version identity for machine-readable output.
pub mod schema;
/// Interactive terminal render session served over a framed duplex socket.
pub mod session;
/// Stream-aware output surfaces (`stdout` data and `stderr` notes) that write bytes to the terminal.
pub mod surface;
/// Per-stream viewport measurement, width resolution, and attended-terminal checks.
pub mod terminal;
/// Injected [`Brand`](theme::Brand), resolved [`Theme`](theme::Theme), color depth, and glyphs.
pub mod theme;
mod widget;
/// Versioned JSON render-intent wire decoder (`{v, elements}` -> `Vec<Element>`).
pub mod wire;

use crate::report::{Detail, Report};
use crate::schema::Schema;

/// What every command answers with: human-readable output and JSON from one type.
///
/// Implementing both on the same type keeps them from drifting—you never add a
/// field to human output without seeing the JSON output beside it. The engine
/// renders [`Project::human`] to a terminal or a pipe and stamps [`Project::json`]
/// with its schema, so a command builds its data once and never writes bytes.
///
/// # Examples
///
/// ```rust
/// use ripht_console::Project;
/// use ripht_console::element::{Element, Tone, facts};
/// use ripht_console::json;
/// use ripht_console::report::{Detail, Report};
/// use ripht_console::schema::Schema;
///
/// struct HealthCheck {
///     workers: usize,
///     ok: bool,
/// }
///
/// impl Project for HealthCheck {
///     fn schema(&self) -> Schema {
///         Schema::new("mytool.health", 1)
///     }
///
///     fn human(&self, detail: Detail) -> Report {
///         let mut report = Report::new().with(facts(None, [("workers", self.workers.to_string())]));
///         if detail.is_verbose() {
///             report = report.noting(Element::status(Tone::Info, "checked live pool"));
///         }
///         if self.ok {
///             report.succeeding("all workers healthy")
///         } else {
///             report.noting(Element::message(Tone::Error, "workers degraded"))
///         }
///     }
///
///     fn json(&self) -> serde_json::Value {
///         serde_json::json!({ "workers": self.workers, "ok": self.ok })
///     }
/// }
///
/// let check = HealthCheck { workers: 4, ok: true };
/// let doc = json::document(&check);
/// assert_eq!(doc["schema"], "mytool.health");
/// assert_eq!(doc["schema_version"], 1);
/// assert_eq!(doc["workers"], 4);
/// assert_eq!(check.human(Detail::Default).entries().len(), 2);
/// ```
pub trait Project {
    /// The identity stamped onto this command's machine-readable answer.
    fn schema(&self) -> Schema;

    /// The human answer, at the verbosity that was asked for.
    fn human(&self, detail: Detail) -> Report;

    /// The machine answer's body. [`json::document`] stamps the schema name and
    /// version, so this returns the body alone.
    fn json(&self) -> serde_json::Value;
}
