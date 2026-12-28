#![warn(missing_docs)]

//! Themed terminal rendering for Ripht-built tools.
//!
//! A program builds [`Element`](element::Element) values that say what to show,
//! and one renderer draws them as styled text on a terminal or as plain text
//! down a pipe. A [`session`] draws them on a live terminal and sends key
//! presses back.
//!
//! # Two tiers
//!
//! [`ripht_terminal`] sits below this crate and reports raw terminal facts
//! (is-a-tty, size, color capability, events, raw mode). `ripht-console` builds
//! the *product-facing* layer on top: a resolved [`Theme`](theme::Theme), a
//! small content model, a pure renderer, and interactive sessions.
//!
//! # Quick start
//!
//! Build [`Element`](element::Element) values describing your output, pair them
//! with a [`Viewport`](terminal::Viewport), and pass both to [`human::render`]:
//!
//! ```rust
//! use ripht_console::element::{Element, Tone};
//! use ripht_console::human;
//! use ripht_console::terminal::Viewport;
//! use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
//!
//! let elements = vec![
//!     Element::title("Runtime check"),
//!     Element::facts(None, [("php", "8.5"), ("extensions", "12")]),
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
/// Pure renderer turning [`element::Element`] trees into styled or plain text.
pub mod human;
mod layout;
/// Thread-safe terminal profile resolved from an explicit snapshot of environment variables.
pub mod profile;
/// The stdout/stderr split between an answer and the commentary about it.
pub mod report;
/// Interactive terminal render session served over a framed duplex socket.
pub mod session;
/// Per-stream viewport measurement and width resolution.
pub mod terminal;
/// Injected [`Brand`](theme::Brand), resolved [`Theme`](theme::Theme), color depth, and glyphs.
pub mod theme;
mod widget;
/// Versioned JSON render-intent wire decoder (`{v, elements}` -> `Vec<Element>`).
pub mod wire;
