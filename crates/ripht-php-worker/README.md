# ripht-php-worker

[![Crates.io](https://img.shields.io/crates/v/ripht-php-worker)](https://crates.io/crates/ripht-php-worker)
[![docs.rs](https://docs.rs/ripht-php-worker/badge.svg)](https://docs.rs/ripht-php-worker)
![Status: Internal](https://img.shields.io/badge/status-internal-lightgrey)

**Worker-side bridge connecting [`ripht-host`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-host) to [`ripht-php-sapi`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-sapi).**

> **Internal crate — no stability promise.** Application code should depend on [`ripht`](https://github.com/riphtstack/ripht). This crate is published only because `ripht`'s `serve` feature depends on it; every Ripht crate in a release shares the exact same version so host and worker always speak the same protocol.

---

## Where it sits

```mermaid
flowchart LR
    host["ripht-host (HTTP & pool)"] <-->|"wire protocol"| worker["ripht-php-worker (PhpWorker)"]
    worker <-->|"in-process calls"| sapi["ripht-php-sapi (PHP)"]
```

- Owns the worker handshake, frame loop, request validation, response sink, completion reports, and `HostPort` (the request-scoped channel PHP natives use to call the host).
- On Unix, keeps PHP application stdout (`fd 3`) and stderr (`fd 2`) isolated from the private protocol response stream (inherited stdout); on Windows, protocol frames travel over dedicated named pipes (`WORKER_CHANNEL_ENV`).
- Holds no listener and no HTTP routing policy—those belong to `ripht-host`.

---

## Verify (workspace contributors)

Building links PHP; configure a prefix with `ripht use 8.5` or `RIPHT_PHP_SAPI_PREFIX` (see [`ripht-php-sapi`'s guide](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-sapi#getting-a-php-prefix)):

```sh
cargo fmt --all -- --check
cargo check -p ripht-php-worker --locked --all-targets
cargo test -p ripht-php-worker --locked --all-targets -- --test-threads=1
cargo clippy -p ripht-php-worker --locked --all-targets --all-features -- -D warnings
cargo doc -p ripht-php-worker --locked --no-deps
```

## License

Rust 1.96+. MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)).
