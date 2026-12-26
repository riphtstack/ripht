# ripht-php-sapi

[![Crates.io](https://img.shields.io/crates/v/ripht-php-sapi)](https://crates.io/crates/ripht-php-sapi)
[![docs.rs](https://docs.rs/ripht-php-sapi/badge.svg)](https://docs.rs/ripht-php-sapi)
[![License: MIT AND PostgreSQL AND PHP-3.01](https://img.shields.io/badge/License-MIT%20AND%20PostgreSQL%20AND%20PHP--3.01-blue.svg)](#license)

Safe, pragmatic Rust bindings for embedding PHP via the embed SAPI.

## Why ripht-php-sapi?
1) Provide tooling that will allow additional PHP tooling to be built in Rust.

2) I hadn't seen another Rust crate offering comparable features.

3) The `ripht` facade, its PHP worker, and the `ripht` command are built on it.

## Execution model

This crate embeds non-ZTS PHP: the engine keeps request state in process
globals, so all PHP work happens on one thread at a time. Overlapping calls
from another thread fail with a typed `WrongThread` error rather than
corrupting engine state. In async hosts,
dedicate one thread (or a single-threaded runtime) to PHP and route requests
to it; requests execute one at a time. There are no plans to support ZTS
builds.

API documentation builds on docs.rs without a PHP prefix; compiling a project
that depends on this crate requires one (next section).

## Getting a PHP prefix

The build statically links a PHP prefix, which must contain:

- `lib/libphp.a` — the embed SAPI built as a static, non-symlink archive
- `lib/*.a` — the archives PHP was linked against
- `include/php/` — PHP headers

The linker-input source is target-specific:

| Target | Required source |
| --- | --- |
| macOS | `bin/php-config`, or staged schema-6 `lib/ripht-link-plan.json` |
| Linux | staged schema-6 `lib/ripht-link-plan.json` |

On macOS, the build derives a plan from `bin/php-config` when none is staged.
A raw `make install` does not install compiler-rt, so a manual
`./configure --enable-embed=static --prefix=…` prefix must be supplemented with
the single archive reported by `clang -print-file-name=libclang_rt.osx.a`,
copied into `<prefix>/lib/`. Ripht's static-PHP prefix producer performs that
step during construction. Linux derivation is unavailable; its prefix producer
must stage the current-name schema-6 plan.

A staged plan is validated and used. On macOS, it is also compared against a
derived plan when derivation succeeds, so a disagreement is visible rather
than silent. Only the canonical `lib/ripht-link-plan.json` filename is
accepted. Plan archive hashes are checked; a hand-edited plan whose seals no
longer match the prefix is rejected.

Point `RIPHT_PHP_SAPI_PREFIX` at a prefix, or install one at a fallback
location the build searches in order:

1. `~/.ripht/php` (recommended)
2. `~/.local/php`
3. `/usr/local`

With `RIPHT_PHP_SAPI_PREFIX` unset, `RIPHT_PHP_VERSION` selects by PHP
version: `8.4` links `~/.ripht/php84` and `8.6` links `~/.ripht/php86`, each
failing when that prefix is unusable; `8.5` searches the list above, and any
other value fails. An explicit
`RIPHT_PHP_SAPI_PREFIX` wins over everything; next comes the build `ripht use`
selected, then `RIPHT_PHP_VERSION` and the list above.

Fallback locations are considered usable only when the archive, required PHP
headers, and target-specific linker-input source produce a valid plan.
Incomplete fallback locations are skipped so a later complete location can be
selected; when none is usable, the build fails listing each with its reason. A
fallback whose plan is derived from `bin/php-config` (macOS, no staged plan)
and whose `php-config` cannot run to completion (it cannot be started, read or
waited on, it is not executable, or it misses its deadline) stops the build with
`RIPHT_PHP_CONFIG_UNAVAILABLE` naming that prefix, so a later fallback holding
another PHP is never linked in its place. An explicit `RIPHT_PHP_SAPI_PREFIX`
that is incomplete fails immediately. ZTS builds are refused (`RIPHT_PHP_ZTS_UNSUPPORTED`), and so is a
PHP release below its branch's security floor (`RIPHT_PHP_SECURITY_FLOOR`):
8.4.29, 8.5.14 and 8.6.1 today, raised with every PHP security release.

Archive-bearing linker directives in the plan use the platform's native
force-load form: macOS `-Wl,-force_load,<archive>` or the ordered GNU sequence
`--whole-archive`, `<archive>`, `--no-whole-archive`. Ripht normalizes either
complete form to one propagating static-link directive. Other archive-bearing
linker argument forms are rejected rather than passed through unvalidated.

### Windows

Each release carries a Windows x86_64 (MSVC) prefix per PHP version,
`ripht-prefix-<v>-php<version>-windows-x86_64.zip`. It holds
`lib/php8embed.lib` (the embed SAPI, core and extensions as one static `/MT`
library), the other `lib/*.lib`, the complete `include/php/` tree and the
staged `lib/ripht-link-plan.json`; Windows never derives a plan. A build of an
unreleased commit is the `windows-php-prefix-<branch>` artifact of the `Windows
PHP prefix` workflow (`.github/workflows/windows-php-prefix.yml`).

`ripht use <version>` in the project downloads that prefix, pins it for Cargo
and writes the `rustflags` below. By hand:

1. Unzip the prefix and set `RIPHT_PHP_SAPI_PREFIX` to its folder, or place it
   at `~/.ripht/php` (`%USERPROFILE%\.ripht\php`).
2. Build for `x86_64-pc-windows-msvc` with `-C target-feature=+crt-static`,
   for example in your project's `.cargo/config.toml`:

   ```toml
   [target.x86_64-pc-windows-msvc]
   rustflags = ["-C", "target-feature=+crt-static"]
   ```

   A `RUSTFLAGS` environment variable replaces that setting, and the build
   refuses a dynamic-CRT target.

Windows iconv is win-iconv, which converts through Windows' own functions:
`ICONV_IMPL` reads `libiconv` and `ICONV_VERSION` reads `0.0`.

## Function tracing

`SapiConfig::function_tracing(true)` registers Ripht's per-function tracer when
the engine starts. **Off by default, and boot-time only** — the registration
window is a module MINIT inside `php_module_startup`, so this cannot be turned
on in a running process, and declining to register is the only zero-cost
option. What gets traced within a registered engine stays changeable at
runtime; whether the engine can trace at all does not.

```rust,no_run
use ripht_php_sapi::{Engine, SapiConfig};

Engine::configure(SapiConfig::new().function_tracing(true))?;
Engine::start()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

Registering also means `extension_loaded('ripht')` is true from PHP — the
module entry is present on every build, whether or not tracing is requested.

*What* gets traced is chosen at runtime, and a change takes effect on the next
request without a restart:

```rust,no_run
use ripht_php_sapi::{Engine, TracePatterns};

Engine::start()?;
Engine::set_trace_patterns(
    &TracePatterns::new()
        .include("App\\*")
        .exclude("Illuminate\\Support\\Str::*"),
)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

A pattern is `Scope::method`, either half optional, either half allowing one
trailing `*`. Exclude wins over include, an empty include list selects nothing,
and matching is case-sensitive. The resulting tree arrives on
`ExecutionResult::trace` / `ExecutionReport::trace`, and reports its own
truncation through `FunctionTrace::dropped`.

## Feature flags

| Feature | Default | Effect |
| --- | --- | --- |
| `serde` | yes | `TryFrom<serde_json::Value>` for `PhpValue` |
| `http` | yes | `http`-crate interop (`WebRequest::from_http_parts`, `from_http_request`) |
| `tracing` | no | Instrumentation via the `tracing` crate |
| `tracer-test-hooks` | no | Test-only, for this crate's own tests: a hidden guard that lowers the tracer's interned-name ceiling. No stability promise |
| `engine-test-hooks` | no | Test-only, for this crate's own tests: compiles engine test hooks into the C shim. No stability promise |

`default = ["serde", "http"]`. Hosts that disable default features keep the
full execution surface; they lose only the `serde` and `http` integrations.

Final binaries that must preserve their own platform-specific archive ordering
build with `RIPHT_PHP_SAPI_LINK_OWNER=consumer` (unset or `ripht` keeps the
default). The consumer must then emit the complete validated static-PHP link
plan itself; Ripht still builds and links its SAPI shim.

## Quick start

```toml
[dependencies]
ripht-php-sapi = "=0.4.0-beta.8"
```

This is the `0.4.0-beta.8` API; the earlier `0.1.0-rc.9` release predates it.

For convenience, the crate provides a `prelude` module — import it with `use ripht_php_sapi::prelude::*;` to get commonly used types.

### Web Example

Simulate an HTTP request. This populates `$_GET`, `$_SERVER`, etc.

```rust,no_run
use ripht_php_sapi::prelude::*;

let script = std::path::Path::new("index.php");

let req = WebRequest::get()
    .uri("/?id=123")
    .header("User-Agent", "Ripht")
    .build(&script)
    .expect("build failed");

let res = Engine::execute(req).expect("execution failed");

assert_eq!(res.status(), 200);
println!("{}", res.text());
```

Execution starts the process-global engine on demand. Apply `SapiConfig` before
the first explicit start, executor acquisition, or execution. Call
`Engine::start()` explicitly only to prove PHP is ready before accepting
work, to select isolated INI startup, or before using live INI and trace
controls.

The query string comes from the request URI; `$_GET['id']` is `"123"` here.

### PUT Method Example

Use `WebRequest::new()` with any HTTP method. The `Method` enum implements `TryFrom<&str>`, making it easy to parse methods from incoming requests:

```rust,no_run
use ripht_php_sapi::prelude::*;

let script = std::path::Path::new("api.php");

let method_str = "pUt";
let method = Method::try_from(method_str).expect("invalid method");

let req = WebRequest::new(method)
    .uri("/users/42")
    .content_type("application/json")
    .body(r#"{"name": "Alice", "email": "alice@example.com"}"#)
    .header("Authorization", "Bearer token123")
    .build(&script)
    .expect("build failed");

let res = Engine::execute(req).expect("execution failed");

println!("Status: {}", res.status());
println!("Response: {}", res.text());
```

### CLI Example

Run a script as if from the command line. This sets CLI-compatible `$argc`/`$argv` and avoids HTTP superglobals. Arguments carry raw bytes end to end — an `OsString` argument that is not valid UTF-8 reaches PHP unchanged.

```rust,no_run
use ripht_php_sapi::prelude::*;

let script = std::path::Path::new("script.php");

let req = CliRequest::new()
    .arg("my-argument")
    .env("MY_ENV_VAR", "value")
    .build(&script)
    .expect("build failed");

let res = Engine::execute(req).expect("execution failed");

println!("{}", res.text());
```

### Hooks Example

`ExecutionHooks` observes the request lifecycle. `on_output` receives the
buffered output once the request finishes and decides whether it stays in
the result body (`OutputAction::Continue`) or is treated as consumed
(`OutputAction::Done`); the return value never affects script execution.
Panics in hook callbacks are contained and recorded on the result rather
than crossing the engine.

```rust,no_run
use ripht_php_sapi::prelude::*;

struct StreamHooks;

impl ExecutionHooks for StreamHooks {
    fn on_output(&mut self, data: &[u8]) -> OutputAction {
        print!("{}", String::from_utf8_lossy(data));

        // Consumed here: drop it from the buffered result body.
        OutputAction::Done
    }
}

let ctx = WebRequest::get()
    .build("index.php")
    .expect("build failed");

Engine::execute_with_hooks(ctx, StreamHooks).expect("execution failed");
```

### Sinks, deadlines, and reports

`execute_with_sink` streams status, headers, and body chunks into a
`ResponseSink` as PHP produces them, and returns an `ExecutionReport`
(`php_success`, `timed_out`, `abort_reason`, `finalized_early`,
`post_finish_duration`). `ExecutionOptions` adds a per-request deadline and
host-side cancellation via `ExecutionControl`.

Deadlines are cooperative: they are observed at output edges and cut off
delivery, but a CPU-bound script that emits nothing is not preempted —
pair them with process-level supervision when a hard stop is required. See
[`sink_and_control.rs`](examples/sink_and_control.rs) and
[`early_finish.rs`](examples/early_finish.rs) for runnable versions,
including `fastcgi_finish_request()` observed from the host side.

Buffered execution (`execute`) holds the full response body in memory with
no size cap; for large or unbounded output, use `execute_with_sink` or
`execute_streaming` instead.

### Native PHP Functions

`native::configure(SapiConfig, functions)` appends host-provided native PHP
functions after Ripht's built-in compatibility functions. Ripht currently registers
`fastcgi_finish_request()` as a built-in, so custom functions are additional
entries rather than a replacement for the built-in table. See
[`native_function.rs`](examples/native_function.rs) for registration and
[`native_bridge.rs`](examples/native_bridge.rs) for passing PHP values
directly across the boundary as typed `PhpValue`s — scalars, strings with
arbitrary bytes, lists, and maps — without JSON tunneling. Every handler enters
through `native::invoke`; its `Call<'_>` is the only safe surface for arguments,
manual tracing, request finish, and the PHP return value. A handler that should
throw — PHP's argument `TypeError`, a `ValueError`, or any declared exception
class — enters through `native::invoke_throwing` and returns a `PhpException`. `native::configure_classes` registers final internal classes whose static
methods are native handlers, before the engine starts. `native::configure_startup`
runs a host hook inside module startup, for installing engine hooks such as a
`zend_compile_file` wrapper from Rust. Opcache wraps `zend_compile_file` after
that hook, so a host wrapper sees cache misses only (a source transform still
applies, since the transformed script is what gets cached), and overriding
`zend_execute_ex` disables the JIT.

## Development notes

- The build script requires a usable PHP prefix with `lib/libphp.a` and the
  schema-6 link plan — see [Getting a PHP prefix](#getting-a-php-prefix).
- Tests run serially (`cargo test -- --test-threads=1`) because the target
  PHP build is non-ZTS.
- Example debug/run helpers and bench configuration are in `.cargo/config.toml.example`.
- Minimum supported Rust version: 1.96.

## Examples

Start here:

- [`basic_execution.rs`](examples/basic_execution.rs) - Simple GET request handling
- [`post_form.rs`](examples/post_form.rs) - Form data handling
- [`post_json.rs`](examples/post_json.rs) - JSON request processing
- [`env_and_ini.rs`](examples/env_and_ini.rs) - Environment variables and INI overrides
- [`cli_script.rs`](examples/cli_script.rs) - CLI-style execution: argv, env, piped input, exit codes
- [`http_interop.rs`](examples/http_interop.rs) - `http`-crate requests in, `http::Response` out
- [`config_and_ini.rs`](examples/config_and_ini.rs) - Engine config vs per-request INI
- [`hooks_basic.rs`](examples/hooks_basic.rs) - Basic hook implementation
- [`streaming_output.rs`](examples/streaming_output.rs) - Output streaming
- [`sink_and_control.rs`](examples/sink_and_control.rs) - Response sink, deadline, and execution report
- [`early_finish.rs`](examples/early_finish.rs) - `fastcgi_finish_request()` observed from the host
- [`error_handling.rs`](examples/error_handling.rs) - Error management
- [`http_server.rs`](examples/http_server.rs) - HTTP server integration
- [`native_function.rs`](examples/native_function.rs) - Registering native PHP functions
- [`native_bridge.rs`](examples/native_bridge.rs) - Typed PHP↔Rust value bridge

More lifecycle and integration examples:

- [`hooks_comprehensive.rs`](examples/hooks_comprehensive.rs) - Full hook lifecycle
- [`session_handling.rs`](examples/session_handling.rs) - PHP sessions
- [`file_upload.rs`](examples/file_upload.rs) - File upload handling
- [`tracing_demo.rs`](examples/tracing_demo.rs) - Observability integration

Hardening demonstrations (edge cases, not onboarding):

- [`exception_recovery.rs`](examples/exception_recovery.rs) - Exception handling
- [`memory_pressure.rs`](examples/memory_pressure.rs) - Memory usage testing
- [`file_io.rs`](examples/file_io.rs) - File system operations
- [`encoding_gauntlet.rs`](examples/encoding_gauntlet.rs) - Character encoding tests

Run any example with:
```bash
cargo run --example <example_name>
```

## Benchmarking

Performance benchmarks are available in the `benches/` directory:

- [`sapi_performance.rs`](benches/sapi_performance.rs) - Ripht-only performance runs
- [`sapi_comparison.rs`](benches/sapi_comparison.rs) - Comparison against php-fpm and FrankenPHP (auto-enables comparison mode and auto-detects binaries on `PATH`)
- [`throughput.rs`](benches/throughput.rs) - Request throughput testing

```bash
# Ripht-only performance
cargo bench --bench sapi_performance

# Comparison run with explicit binaries
BENCH_FPM_BIN=/path/to/php-fpm \
    BENCH_FRANKENPHP_BIN=/path/to/frankenphp \
    cargo bench --bench sapi_comparison
```

For benchmark configuration and debug helpers, see `.cargo/config.toml.example`.

## Support My Work
- [Patreon](https://www.patreon.com/cw/jhavenz)

## Contributing

If you'd like to help, small and focused changes are appreciated. See
[CONTRIBUTING.md](CONTRIBUTING.md) for development setup.

## License

`MIT AND PostgreSQL AND PHP-3.01`:

| Part | License | Text |
| --- | --- | --- |
| Ripht's own code | MIT | `LICENSE` |
| Code derived from php-src | PHP License 3.01 | `LICENSE-PHP` |
| `csrc/vendor/php-*/ps_title.c`, which php-src adopted from PostgreSQL | PostgreSQL License | the file's own header |
