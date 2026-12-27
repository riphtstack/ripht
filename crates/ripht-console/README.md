# ripht-console

[![Crates.io](https://img.shields.io/crates/v/ripht-console)](https://crates.io/crates/ripht-console)
[![docs.rs](https://docs.rs/ripht-console/badge.svg)](https://docs.rs/ripht-console)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**Produce your command's output once—`ripht-console` renders styled colors and glyphs on a terminal, plain ASCII down a pipe, or versioned JSON for `--json`.**

No duplicate print statements per format and no drift between human and machine output. Inject your own `Brand` colors and glyphs without forking the renderer.

> Built on [`ripht-terminal`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-terminal), which handles low-level terminal detection and raw mode. Pre-1.0 beta.

---

## One value, three outputs

```mermaid
flowchart LR
    val["Your command data"] --> decide{"Output target"}
    decide -->|"interactive TTY"| tty["Styled colors & glyphs"]
    decide -->|"piped / NO_COLOR"| plain["Clean plain / ASCII text"]
    decide -->|"--json"| json["Versioned JSON document"]
```

---

## Try the live gallery right now

See every table, tree, status badge, spinner, and progress bar animate in your own terminal:

```sh
cargo run -p ripht-console --example gallery
cargo run -p ripht-console --example gallery -- ascii   # force plain no-color fallback
```

---

## Building blocks

| Area | Main types | What it does |
| --- | --- | --- |
| **Content model** | `Element`, `Column`, `Text`, `Tone`, `TreeNode` | Titles, sections, facts, aligned tables, trees, status lines, spinners, progress bars, and prompt inputs |
| **Live output & sessions** | `live::LiveRegion`, `session` module | Replaceable live status cards (with pipe-safe fallback) and interactive terminal render sessions |
| **Unified contract** | `Project` trait | Implement `schema()`, `human()`, and `json()` once per command |
| **Theming & detection** | `Viewport`, `Theme`, `Brand` | Automatic color depth, glyph depth, and width detection with env overrides |

---

## Quick example

```rust
use ripht_console::element::{Column, Element, Text, Tone};
use ripht_console::human;
use ripht_console::report::Stream;
use ripht_console::terminal::Viewport;
use ripht_console::theme::Brand;

fn main() {
    let elements = vec![
        Element::title("deploy"),
        Element::Table {
            columns: vec![Column::new("extension"), Column::aligned_end("size")],
            rows: vec![
                vec![Text::new("opcache"), Text::new("1.2M")],
                vec![Text::new("pdo_mysql"), Text::new("0.4M")],
            ],
            hidden: 0,
        },
        Element::status(Tone::Success, "runtime ready"),
    ];

    let viewport = Viewport::of(Stream::Answer, Brand::default(), Some("RIPHT_THEME"));
    print!("{}", human::render(&elements, viewport));
}
```

**Using PHP?** Scripts run under `ripht run` (with its default `console` feature enabled) can open the `"console"` duplex endpoint to render through this exact terminal engine.

---

## Install & license

```sh
cargo add ripht-console
```

Rust 1.96+. MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)).
