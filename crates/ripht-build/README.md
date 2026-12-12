# ripht-build

Reproducible construction of static PHP runtimes.

It owns construction inputs and provider execution, the content-addressed runtime store of runtime generations, and the deterministic archive of an application's file tree with its content-addressed cache. Product configuration remains with the consumer.

With the `cli` feature it builds `ripht-prefix`, which crafts a static-php-cli recipe and stages a finished build as a Ripht PHP prefix.

Most applications depend on [`ripht`](https://docs.rs/ripht), which re-exports this crate's public surface behind its features.

## Install

```toml
[dependencies]
ripht-build = "=0.4.0-beta.2"
```

API documentation: <https://docs.rs/ripht-build>.

## Requirements

Rust 1.96 or newer. MIT licensed (see `LICENSE`).
