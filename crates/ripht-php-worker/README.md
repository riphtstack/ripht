# ripht-php-worker

Worker-side bridge for Ripht's PHP host. This crate is internal to Ripht: its
API carries no stability promise, and it is published because `ripht` depends
on it for serving (the `serve` feature).

The crate owns the framed protocol, versioned PHP request payload, response
sink, control messages, execution reports, and `HostPort`, the request-scoped
port natives use to ask the host. `ripht-host` owns HTTP routing,
worker supervision, admission, and public host-facing types. The worker bridge
depends on `ripht-php-sapi`; it does not depend on the host.

The wire protocol is an implementation detail shared between a host and the
workers it spawns, not a surface anything else builds against. Every Ripht
crate is published at the same version and pins the others exactly, so a host
and its workers built from one release speak the same protocol.

## Verify

Building links PHP: set `RIPHT_PHP_SAPI_PREFIX` as the `ripht-php-sapi` README
describes. From the workspace root:

```text
cargo fmt --all -- --check
cargo check -p ripht-php-worker --locked --all-targets
cargo test -p ripht-php-worker --locked --all-targets -- --test-threads=1
cargo clippy -p ripht-php-worker --locked --all-targets --all-features -- -D warnings
cargo doc -p ripht-php-worker --locked --no-deps
```

The worker preserves its inherited stdout as a private response-frame stream,
then restores PHP application stdout from fd 3. Application stderr stays on fd
2. The host must install fd 3 before spawning a protocol v8 worker.

## License

MIT (see `LICENSE`).
