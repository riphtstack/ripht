//! A gallery of every rendered element and widget — run it to SEE the engine in your terminal.
//!
//! The PHP prompt library only builds render-INTENTS (the `{v, elements}` wire); the actual drawing
//! lives here in Rust (`human::render` + `widget.rs`). This example calls the renderer directly, so it
//! shows the real styled output — colors, glyphs, tables, and the interactive widgets — with no PHP,
//! no natives, and no reactor. It also animates a spinner and a progress bar in place so you can watch
//! them move.
//!
//! Run:
//!   cargo run -p ripht-console --example gallery
//!   cargo run -p ripht-console --example gallery -- ascii   # force the ASCII / no-color fallback

use std::io::Write;
use std::thread::sleep;
use std::time::Duration;

use ripht_console::element::{self, Column, Element, StatusEmphasis, Text, Tone, TreeNode};
use ripht_console::human;
use ripht_console::report::Stream;
use ripht_console::terminal::Viewport;
use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};

fn main() {
    let ascii = std::env::args().any(|arg| arg == "ascii");
    let viewport = if ascii {
        // The fallback a dumb terminal or a pipe gets: ASCII glyphs, no color.
        Viewport {
            theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
            color: false,
            width: Some(72),
            height: None,
        }
    } else {
        // The real terminal: color + glyph depth + width read from the device now.
        Viewport::of(Stream::Answer, Brand::default(), Some("RIPHT_THEME"))
    };

    print!("{}", human::render(&gallery(), viewport));

    // The two widgets that move: redraw one line in place so they actually animate.
    animate_spinner(viewport);
    animate_progress(viewport);
}

/// One of everything the engine can draw — the report elements, then the interactive widgets frozen
/// at a representative state.
fn gallery() -> Vec<Element> {
    vec![
        Element::title("Ripht Console — gallery"),
        Element::section("Report elements"),
        element::facts(
            Some("build"),
            [
                ("version", "0.3.0-beta.1"),
                ("php", "8.5.12"),
                ("target", "aarch64-apple-darwin"),
            ],
        ),
        Element::Table {
            columns: vec![
                Column::new("extension"),
                Column::new("version"),
                Column::aligned_end("size"),
            ],
            rows: vec![
                vec![
                    Text::new("igbinary"),
                    Text::new("3.2.16"),
                    Text::new("0.3M"),
                ],
                vec![
                    Text::new("pdo_mysql"),
                    Text::new("8.5.12"),
                    Text::new("0.4M"),
                ],
                vec![Text::new("opcache"), Text::new("8.5.12"), Text::new("1.2M")],
            ],
            hidden: 4,
        },
        Element::status(Tone::Success, "runtime ready"),
        Element::Status {
            tone: Tone::Error,
            emphasis: StatusEmphasis::Subject,
            subject: "app/Http/ProfileController.php:72".to_string(),
            detail: Some("method.nonObject".to_string()),
        },
        Element::child("Cannot call method delete() on App\\Models\\User|null."),
        Element::status(Tone::Warn, "1 extension is out of date"),
        Element::status(Tone::Info, "using the coherent Ripht-built prefix"),
        Element::message(Tone::Error, "no runtime generation selected")
            .hinting("ripht runtime use"),
        Element::status_rule(Tone::Success, "3 checks passed"),
        Element::section("Interactive widgets"),
        Element::input("project name", "grace", 5, false),
        Element::input("passphrase", "hunter2", 7, true),
        Element::confirm("proceed with install?", true),
        Element::choice_list(
            "database driver",
            ["mysql".into(), "pgsql".into(), "sqlite".into()],
            1,
            None,
        ),
        Element::MultiChoiceList {
            label: "features".to_string(),
            items: vec![
                "auth".into(),
                "cache".into(),
                "queue".into(),
                "websockets".into(),
            ],
            active: 2,
            selected: vec![0, 2],
        },
        Element::NumberField {
            label: "workers".to_string(),
            value: "4".to_string(),
            min: Some(1.0),
            max: Some(16.0),
            step: Some(1.0),
        },
        Element::PathField {
            label: "project directory".to_string(),
            value: "src/".to_string(),
            cursor: 4,
            completions: vec![
                "src/Contract/".into(),
                "src/Render/".into(),
                "src/Prompt/".into(),
            ],
        },
        Element::Tree {
            nodes: vec![
                TreeNode {
                    label: "src".into(),
                    depth: 0,
                    expandable: true,
                    expanded: true,
                },
                TreeNode {
                    label: "Contract".into(),
                    depth: 1,
                    expandable: true,
                    expanded: false,
                },
                TreeNode {
                    label: "Render".into(),
                    depth: 1,
                    expandable: false,
                    expanded: false,
                },
                TreeNode {
                    label: "tests".into(),
                    depth: 0,
                    expandable: true,
                    expanded: false,
                },
            ],
            cursor: 1,
        },
    ]
}

/// Redraw a spinner line in place so it actually spins for a couple of seconds.
fn animate_spinner(viewport: Viewport) {
    for frame in 0..24 {
        let line = human::render(
            &[Element::spinner("building the runtime store", frame)],
            viewport,
        );
        print!("\r\u{1b}[2K{}", line.trim_end_matches('\n'));
        let _ = std::io::stdout().flush();
        sleep(Duration::from_millis(80));
    }
    // Land on a finished status instead of a stopped spinner.
    print!("\r\u{1b}[2K");
    print!(
        "{}",
        human::render(&[Element::status(Tone::Success, "runtime built")], viewport)
    );
}

/// Fill a progress bar in place from 0 to 100%.
fn animate_progress(viewport: Viewport) {
    for step in 0..=20 {
        let line = human::render(
            &[Element::progress(
                "downloading dependencies",
                f64::from(step) / 20.0,
            )],
            viewport,
        );
        print!("\r\u{1b}[2K{}", line.trim_end_matches('\n'));
        let _ = std::io::stdout().flush();
        sleep(Duration::from_millis(60));
    }
    println!();
}
