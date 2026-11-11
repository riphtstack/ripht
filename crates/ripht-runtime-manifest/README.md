# ripht-runtime-manifest

Provider-neutral PHP runtime identity and static-link manifest validation.

It defines the immutable runtime profile and the schema-5 static PHP link-plan contract shared by builders, hosts, and final link owners, and holds the PHP security floor every prefix is checked against. It does not initialize PHP, start workers, or depend on an async runtime.

Most applications depend on [`ripht`](https://docs.rs/ripht), which re-exports this crate's public surface behind its features.

## Install

```toml
[dependencies]
ripht-runtime-manifest = "=0.3.0-beta.1"
```

API documentation: <https://docs.rs/ripht-runtime-manifest>.

## Requirements

Rust 1.96 or newer. MIT licensed (see `LICENSE`).
