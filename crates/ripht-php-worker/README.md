# ripht-php-worker

Private worker-side bridge for Ripht's PHP host. This crate is internal to
Ripht: its API carries no stability promise, and it is published only because
`ripht-host` depends on it.

The crate owns the framed protocol, versioned PHP request payload, response
sink, control messages, execution reports, and `HostPort`, the request-scoped
port natives use to ask the host. `ripht-host` owns HTTP routing,
worker supervision, admission, and public host-facing types. The worker bridge
depends on `ripht-php-sapi`; it does not depend on the host.

## Source checkout

The development source tuple uses three sibling repositories:

```text
Ripht/
├── ripht-host/
├── ripht-php-sapi/
└── ripht-php-worker/
```

The worker is intentionally a private path dependency: the wire protocol is an
implementation detail shared between a host and the workers it spawns, not a
surface anything else builds against. A consumer stages all three crates
together when composing a runtime source tree.

## Verify

```text
cargo fmt --all -- --check
DOCS_RS=1 cargo check --locked --all-targets
DOCS_RS=1 cargo test --locked --all-targets -- --test-threads=1
DOCS_RS=1 cargo clippy --locked --all-targets --all-features -- -D warnings
DOCS_RS=1 cargo doc --locked --no-deps
```

The worker preserves its inherited stdout as a private response-frame stream,
then restores PHP application stdout from fd 3. Application stderr stays on fd
2. The host must install fd 3 before spawning a protocol v8 worker.

## License

MIT (see `LICENSE`).
