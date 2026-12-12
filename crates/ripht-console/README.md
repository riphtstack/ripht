# ripht-console

Themed terminal rendering, content model, and prompts for Ripht-built tools.

A command produces a value, and exactly one place turns that value into bytes: styled text on a terminal, plain text down a pipe, or a versioned JSON document. It builds on [`ripht-terminal`](https://docs.rs/ripht-terminal), which reports the raw terminal facts.

## Install

```toml
[dependencies]
ripht-console = "=0.4.0-beta.2"
```

API documentation: <https://docs.rs/ripht-console>.

## Requirements

Rust 1.96 or newer. MIT licensed (see `LICENSE`).
