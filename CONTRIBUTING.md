# Contributing to Ripht PHP SAPI

Thank you for your interest in contributing! This document covers development setup and guidelines.

## Development Setup

### PHP Requirements

The build statically links a PHP prefix containing `lib/libphp.a`, the required
static archives, and `include/php/`. macOS additionally requires
`bin/php-config` or a staged schema-5 `lib/ripht-link-plan.json`; Linux requires
the staged current-name plan because derivation is unavailable there. A staged
macOS plan is used and cross-checked when derivation succeeds.

Practical setup: install a prefix at `~/.ripht/php` so
multiple Rust/PHP tools can share one static PHP build — the build checks it
automatically when `RIPHT_PHP_SAPI_PREFIX` is not set (then `~/.local/php`,
then `/usr/local`). Ripht consumes a PHP installation prefix, not a source
checkout; keep build work/cache directories outside this repo.

Use the complete-prefix producer or manual setup described in
[Getting a PHP prefix](README.md#getting-a-php-prefix). A raw `make install`
does not install compiler-rt; supplement a manual macOS prefix with exactly one
`lib/libclang_rt*.a` archive before selecting it. A Linux producer must also
stage the current-name schema-5 plan. The older `lib/consumer-link-plan.json`
remains warning-bearing compatibility input only.

### Building the Crate

```bash
cargo build
```

### Running Tests

Tests must run serially because PHP NTS is not thread-safe:

```bash
RUST_TEST_THREADS=1 cargo test
```

### Running Examples

```bash
cargo run --example basic_execution
cargo run --example http_server
```

### Running Benchmarks

```bash
cargo bench --bench sapi_performance
```

To compare against external PHP servers (binaries auto-detected on `PATH`,
or set explicitly):

```bash
BENCH_FPM_BIN=/path/to/php-fpm \
    BENCH_FRANKENPHP_BIN=/path/to/frankenphp \
    cargo bench --bench sapi_comparison
```

## Code Style

- Run `cargo fmt` before committing
- Run `cargo clippy` and address warnings
- Follow existing patterns in the codebase

## Pull Requests

- Keep changes focused and small
- Add tests for new functionality
- Update documentation as needed
- Ensure all tests pass before submitting

## Questions?

Open an issue if you have questions about the codebase or need help with setup.
