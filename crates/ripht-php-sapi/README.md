# ripht-php-sapi

[![Crates.io](https://img.shields.io/crates/v/ripht-php-sapi)](https://crates.io/crates/ripht-php-sapi)
[![docs.rs](https://docs.rs/ripht-php-sapi/badge.svg)](https://docs.rs/ripht-php-sapi)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**Run PHP directly inside your Rust process—superglobals, headers, streaming output, and call tracing with zero HTTP server or FastCGI overhead.**

> Building an app or exposing safe Rust classes/functions to PHP? Start with the [`ripht`](https://github.com/riphtstack/ripht) facade—it wraps this engine with `App`, HTTP serving, and `PhpClass` / `PhpFunction`. Use `ripht-php-sapi` directly when you want low-level control over PHP execution. Pre-1.0 beta.

---

## Which execute method?

| You want | Call | Returns |
| --- | --- | --- |
| The whole response in memory | `Engine::execute` | `ExecutionResult` |
| Output chunks as PHP writes them | `Engine::execute_streaming` | `ExecutionResult` |
| Callbacks for start, headers, output, finish | `Engine::execute_with_hooks` | `ExecutionResult` |
| Full host control over status, headers, and body | `Engine::execute_with_sink` | `ExecutionReport` |
| Sink control plus a deadline or cancellation | `Engine::execute_with_sink_and_options` | `ExecutionReport` |

`Engine::execute` starts PHP on demand—no manual boot required. For large or unbounded output, switch to streaming or a sink so the body is not buffered in memory.

---

## Quick examples

### Run a web request in-process

```rust,no_run
use ripht_php_sapi::{Engine, WebRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let request = WebRequest::get()
        .uri("/api/users?id=42")
        .header("Accept", "application/json")
        .build("public/index.php")?;

    let result = Engine::execute(request)?;
    println!("{} {}", result.status(), result.text());
    Ok(())
}
```

### Run a CLI script with arguments and input

Non-zero `exit()` codes come back as `result.exit_status()` rather than a Rust error:

```rust,no_run
use ripht_php_sapi::{CliRequest, Engine};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let request = CliRequest::new()
        .arg("--loud")
        .env("APP_ENV", "production")
        .input("hello\n")
        .build("bin/console")?;

    let result = Engine::execute(request)?;
    print!("{}", result.text());
    assert_eq!(result.exit_status(), 0);
    Ok(())
}
```

### Stream PHP output chunk by chunk

```rust,no_run
use ripht_php_sapi::{Engine, WebRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let request = WebRequest::get().build("public/stream.php")?;

    Engine::execute_streaming(request, |chunk| {
        print!("{}", String::from_utf8_lossy(chunk));
    })?;
    Ok(())
}
```

### Trace PHP function calls

Tracing is off by default for zero overhead. Turn it on once before starting the engine, then pick which functions to watch on the next request:

```rust,no_run
use ripht_php_sapi::{Engine, SapiConfig, TracePatterns};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    Engine::configure(SapiConfig::new().function_tracing(true))?;
    Engine::start()?;
    Engine::set_trace_patterns(
        &TracePatterns::new()
            .include("App\\*")
            .include("PDO::*")
            .exclude("App\\Internal\\*"),
    )?;
    Ok(())
}
```

Read recorded calls from `result.trace()`. Need PHP to call back into Rust? Prefer `ripht`'s safe `PhpFunction` / `PhpClass` API, or see [`examples/native_function.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/native_function.rs) for the raw FFI path.

---

## One request per process

This crate statically links non-thread-safe (non-ZTS) PHP:

- **Faster execution:** Skips the per-thread global lookup cost of ZTS builds.
- **Safe concurrency guard:** Only one thread may run PHP at a time. Overlapping calls fail cleanly with `WrongThread` rather than corrupting memory.
- **Parallel HTTP:** Run one request per worker process using [`ripht-host`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-host) (or `ripht`'s `App::serve`).

---

## Getting a PHP prefix

API docs build on docs.rs without PHP. Compiling a project that links this crate needs a static PHP prefix.

**Fastest path (automatic):** Install [`ripht-cli`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-cli) and run `ripht use 8.5`. Ripht downloads a prebuilt static PHP runtime and configures Cargo to link it automatically.

**Custom prefix (override):** Set `RIPHT_PHP_SAPI_PREFIX` to any directory containing:

- `lib/libphp.a` on macOS/Linux (or `lib/php8embed.lib` on Windows) plus its companion static archives
- `include/php/` headers
- A staged schema-6 `lib/ripht-link-plan.json` (Linux and Windows required; macOS derives from `bin/php-config` if omitted)

If neither `RIPHT_PHP_SAPI_PREFIX` nor `ripht use` selects a build, the build script checks `~/.ripht/php`, `~/.local/php`, and `/usr/local` in order. Setting `RIPHT_PHP_VERSION` (`8.4`, `8.5`, or `8.6`; any other value fails) requires that branch whether the prefix comes from `RIPHT_PHP_SAPI_PREFIX`, `RIPHT_PHP_BUILD`, `ripht use`, or a fallback—with no build selected, `8.4` checks `~/.ripht/php84`, `8.6` checks `~/.ripht/php86`, and `8.5` searches the fallbacks for PHP 8.5. When `RIPHT_BUILD_STORE` is set, it must name an existing directory.

Every prefix must be non-thread-safe PHP at or above its branch security floor (`8.4.29`, `8.5.14`, or `8.6.1`). Windows targets require MSVC with `-C target-feature=+crt-static`. Full build and custom-extension guide: [Shipping →](https://github.com/riphtstack/ripht/blob/main/docs/shipping.md)

---

## Feature flags

| Feature | Default | Adds |
| --- | --- | --- |
| `serde-json` | yes | `TryFrom<serde_json::Value>` for `native::PhpValue` |
| `http` | yes | `from_http_parts` / `from_http_request` helpers and `ExecutionResult::into_http_response` for the `http` crate |
| `tracing` | no | Structured spans and events through the `tracing` crate; your program installs the subscriber |

---

## Runnable examples

Tests and examples run serially because PHP is non-ZTS (`-- --test-threads=1`).

| Example | Shows |
| --- | --- |
| [`basic_execution.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/basic_execution.rs) | Web request and response body |
| [`cli_script.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/cli_script.rs) | Arguments, env vars, piped input, exit statuses |
| [`streaming_output.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/streaming_output.rs) | Chunk-by-chunk output streaming |
| [`native_function.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/native_function.rs) | Low-level Rust function callable from PHP |
| [`sink_and_control.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/sink_and_control.rs) | Response sinks, deadlines, and cancellation |
| [`post_json.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/post_json.rs) | JSON payloads |

---

## License

`MIT AND PostgreSQL AND PHP-3.01`. The PostgreSQL terms apply to the vendored [`ps_title.c`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c). See [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE) and [`LICENSE-PHP`](https://github.com/riphtstack/ripht/blob/main/LICENSE-PHP).
