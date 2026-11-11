# ripht-php-ast

Typed PHP source parsing, indexing, and queries without a PHP runtime.

Parsing is portable. Descriptor-relative project indexing is available on macOS and Linux, where every traversed component can be opened without following symbolic links.

Most applications depend on [`ripht`](https://docs.rs/ripht), which re-exports this crate's public surface behind its features.

## Install

```toml
[dependencies]
ripht-php-ast = "=0.3.0-beta.1"
```

API documentation: <https://docs.rs/ripht-php-ast>.

## Requirements

Rust 1.96 or newer. MIT licensed (see `LICENSE`).
