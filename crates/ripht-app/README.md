# ripht-app

PHP application discovery without starting the PHP engine.

It locates a project's Composer manifest, discovers its entrypoints, and records immutable project and environment-variable metadata, all without a PHP runtime.

Most applications depend on [`ripht`](https://docs.rs/ripht), which re-exports this crate's public surface behind its features.

## Install

```toml
[dependencies]
ripht-app = "=0.4.0-beta.1"
```

API documentation: <https://docs.rs/ripht-app>.

## Requirements

Rust 1.96 or newer. MIT licensed (see `LICENSE`).
