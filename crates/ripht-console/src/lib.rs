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

pub mod element;
pub mod human;
pub mod report;
pub mod terminal;
pub mod theme;
