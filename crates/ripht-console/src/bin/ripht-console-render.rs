//! The compiled render endpoint: read a render-intent wire (`{v, elements}` JSON) on stdin, decode it,
//! and draw it to stdout with the engine's renderer.
//!
//! This standalone binary is a compatibility and test artifact for exercising [`wire::decode`] and
//! [`human::render`] without opening a console session. Color depth and width are read from the
//! connected terminal, so inheriting a tty on stdout gives the real styled output.
//!
//! Usage: `<emit wire> | ripht-console-render [ascii]` (`ascii` forces the no-color / ASCII fallback).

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
