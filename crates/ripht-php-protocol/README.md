# ripht-php-protocol

The versioned wire contract shared by Ripht hosts and PHP workers.

It owns only versioned data and byte framing. It does not execute PHP, spawn workers, serve HTTP, or choose host policy.

This crate is internal to Ripht. Its API carries no stability promise, and it is published only because the crates that depend on it are.

## Install

```toml
[dependencies]
ripht-php-protocol = "=0.4.0-beta.1"
```

API documentation: <https://docs.rs/ripht-php-protocol>.

## Requirements

Rust 1.96 or newer. MIT licensed (see `LICENSE`).
