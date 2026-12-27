//! Standalone render-wire CLI: reads a `{v, elements}` JSON envelope from
//! stdin, decodes it through [`ripht_console::wire::decode`], and writes the
//! rendered output to stdout via [`ripht_console::human::render`].
//!
//! This binary is a test and verification tool for exercising the wire decoder
//! and renderer directly without opening a duplex console session. Color depth
//! and column width are measured from stdout, so running it in a live terminal
//! produces styled output while piping produces plain text.
//!
//! Usage: `<emit wire> | ripht-console-render [ascii|--ascii]`
//! (`ascii` or `--ascii` forces the 80-column no-color ASCII fallback).

use std::io::{self, Read, Write};

use ripht_console::element::{Element, Tone};
use ripht_console::human;
use ripht_console::report::Stream;
use ripht_console::session::MAX_FRAME;
use ripht_console::terminal::Viewport;
use ripht_console::theme::{Brand, Depth, Glyphs, Ground, Theme};
use ripht_console::wire;

fn main() -> io::Result<()> {
    let ascii = std::env::args().any(|arg| arg == "ascii" || arg == "--ascii");
    let viewport = if ascii {
        Viewport {
            theme: Theme::new(Depth::Basic, Glyphs::Ascii, Ground::Dark, Brand::default()),
            color: false,
            width: Some(80),
            height: None,
        }
    } else {
        Viewport::of(Stream::Answer, Brand::default(), Some("RIPHT_THEME"))
    };

    let mut input = Vec::new();
    io::stdin()
        .take((MAX_FRAME as u64).saturating_add(1))
        .read_to_end(&mut input)?;

    let decoded = if input.len() > MAX_FRAME {
        Err(format!(
            "render wire exceeds the {MAX_FRAME}-byte frame limit"
        ))
    } else {
        serde_json::from_slice(&input)
            .map_err(|error| error.to_string())
            .and_then(wire::decode)
    };
    let elements = match decoded {
        Ok(elements) => elements,
        // The wire contract: a payload the engine cannot decode renders AS a diagnostic, never a panic.
        Err(reason) => vec![Element::message(
            Tone::Error,
            format!("render wire: {reason}"),
        )],
    };

    let rendered = human::render(&elements, viewport);
    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    stdout.write_all(rendered.as_bytes())?;
    stdout.flush()
}
