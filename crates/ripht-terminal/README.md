# ripht-terminal

Backend-neutral terminal facts, events, and restoration.

Terminal state is measured per descriptor. Rendering, prompts, themes, glyphs, and unattended-operation policy belong to the calling product.

The crate installs no signal handlers. Callers route catchable signals through a safe notification mechanism, such as `signal-hook`'s iterator or a self-pipe, and restore terminal state from normal thread context. Forced termination paths that run no destructors (`SIGKILL`, `std::process::abort`, `std::process::exit`) cannot restore terminal state.

Most applications depend on [`ripht`](https://docs.rs/ripht), which re-exports this crate's public surface behind its features.

## Install

```toml
[dependencies]
ripht-terminal = "=0.4.0-beta.1"
```

API documentation: <https://docs.rs/ripht-terminal>.

## Requirements

Rust 1.96 or newer. MIT licensed (see `LICENSE`).
