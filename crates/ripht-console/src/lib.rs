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
//! [`ripht_terminal`](https://docs.rs/ripht-terminal) sits below this crate and
//! reports raw terminal facts (is-a-tty, size, color capability, events, raw
//! mode). `ripht-console` builds the *product-facing* layer on top: a resolved
//! [`Theme`](theme::Theme), a small content model, a pure renderer, and one
//! byte-writing surface.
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

pub mod element;
pub mod facts;
pub mod help;
pub mod human;
pub mod json;
mod layout;
pub mod live;
pub mod report;
pub mod schema;
pub mod session;
pub mod surface;
pub mod terminal;
pub mod theme;
mod widget;
pub mod wire;

use crate::report::{Detail, Report};
use crate::schema::Schema;

/// What every command answers with.
///
/// Two projections of one value. Implementing both on the same type keeps them
/// from drifting: there is no way to add a field to the human render without
/// looking at the JSON one, because they sit together. The engine renders
/// [`Project::human`] to a terminal or a pipe and stamps [`Project::json`] with
/// its schema, so a command states its content once and never writes bytes.
pub trait Project {
    /// The identity stamped onto this command's machine-readable answer.
    fn schema(&self) -> Schema;

    /// The human answer, at the verbosity that was asked for.
    fn human(&self, detail: Detail) -> Report;

    /// The machine answer's body. [`json::document`] stamps the schema name and
    /// version, so this returns the body alone.
    fn json(&self) -> serde_json::Value;
}
