# ripht-terminal

[![Crates.io](https://img.shields.io/crates/v/ripht-terminal)](https://crates.io/crates/ripht-terminal)
[![docs.rs](https://docs.rs/ripht-terminal/badge.svg)](https://docs.rs/ripht-terminal)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**Detect terminal size and color depth, read keyboard and mouse events, enter raw mode or alternate screen, and restore the terminal cleanly across macOS, Linux, and Windows.**

> Most applications depend on [`ripht`](https://github.com/riphtstack/ripht) (`terminal` feature) or [`ripht-console`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-console). Pre-1.0 beta.

---

## Which crate do I need?

| Goal | Use |
| --- | --- |
| Styled output, tables, trees, spinners, prompts, and `--json` | [`ripht-console`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-console) |
| Low-level terminal facts, raw mode, alt screen, and key/mouse input | `ripht-terminal` (this crate) |

---

## Core capabilities

| API | What it does |
| --- | --- |
| `inspect_terminal` / `measure_color` | Measures whether a descriptor is a TTY, its rows/columns, color depth (`TrueColor`, `Ansi256`, `Ansi16`, `None`), and foreground status |
| `RawMode` | Guard that enables raw input mode and restores terminal settings on drop (or retryable `restore()`) |
| `AltScreen` | Guard for entering and cleanly leaving the alternate screen buffer |
| `TerminalInput` / `TerminalOutput` | Keyboard and mouse event reading and bounded output draining |
| `event_feed` | Channel pair (`EventSender` / `EventReceiver`) for passing terminal events between threads |

---

## Quick example

```rust
use ripht_terminal::{RawMode, TerminalFacts, inspect_terminal};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let facts = inspect_terminal(
        std::io::stdout(),
        std::env::var_os("TERM").as_deref(),
        std::env::var_os("COLORTERM").as_deref(),
        std::env::var_os("NO_COLOR").is_some(),
    );

    match facts {
        TerminalFacts::Attached(info) => {
            println!("color: {:?}, size: {:?}", info.color(), info.size());
            let _raw = RawMode::enable()?;
            // Terminal settings are restored automatically when `_raw` drops.
        }
        TerminalFacts::Redirected => println!("stdout is piped or redirected"),
        _ => println!("unknown terminal state"),
    }
    Ok(())
}
```

## Signals & clean shutdown

`ripht-terminal` installs **no global signal handlers** so it never fights your application. Route Ctrl-C or `SIGTERM` to normal thread code (for example via `signal-hook`) and let `RawMode` drop or call `restore()` there—forced exits like `SIGKILL` or `std::process::exit` skip destructors and cannot restore terminal state.

---

## Install & license

```sh
cargo add ripht-terminal
```

Or via `ripht`:

```sh
cargo add ripht --features terminal
```

Rust 1.96+. MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)).
