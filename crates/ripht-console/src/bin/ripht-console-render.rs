//! The compiled render endpoint: read a render-intent wire (`{v, elements}` JSON) on stdin, decode it,
//! and draw it to stdout with the engine's renderer.
//!
//! This is the standalone, pipe-fed counterpart to the in-process `ripht_console_render` native — same
//! wire, same [`wire::decode`], same [`human::render`]. A PHP tool (or anything) pipes the wire it built
//! here and the bytes written back are exactly what the native will draw once it lands; only the
//! transport differs (a process pipe now, an in-process call at Phase 3). Color depth and width are read
//! from the connected terminal, so inheriting a tty on stdout gives the real styled output.
//!
//! Usage: `<emit wire> | ripht-console-render [ascii]` (`ascii` forces the no-color / ASCII fallback).

use std::io::{self, Read, Write};

use ripht_console::element::{Element, Tone};
use ripht_console::human;
use ripht_console::report::Stream;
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
        }
    } else {
        Viewport::of(Stream::Answer, Brand::default(), Some("RIPHT_THEME"))
    };

    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;

    let elements = match serde_json::from_str(&input)
        .map_err(|error| error.to_string())
        .and_then(wire::decode)
    {
        Ok(elements) => elements,
        // The wire contract: a payload the engine cannot decode renders AS a diagnostic, never a panic.
        Err(reason) => vec![Element::message(
            Tone::Error,
            format!("render wire: {reason}"),
        )],
    };

    print!("{}", human::render(&elements, viewport));
    io::stdout().flush()
}
