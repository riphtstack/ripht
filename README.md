<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://github.com/riphtstack/ripht/raw/HEAD/assets/hero-dark.svg?sanitize=true">
  <source media="(prefers-color-scheme: light)" srcset="https://github.com/riphtstack/ripht/raw/HEAD/assets/hero-light.svg?sanitize=true">
  <img alt="Ripht — PHP inside your Rust binary" src="https://github.com/riphtstack/ripht/raw/HEAD/assets/hero-light.svg?sanitize=true" width="100%">
</picture>

<br>

[![CI](https://github.com/riphtstack/ripht/actions/workflows/ci.yml/badge.svg)](https://github.com/riphtstack/ripht/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/ripht)](https://crates.io/crates/ripht)
[![docs.rs](https://img.shields.io/docsrs/ripht)](https://docs.rs/ripht)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**[Install](#install)** · **[PHP included](#php-included--versions--extensions-out-of-the-box)** · **[Showcase](#six-things-you-can-build-today)** · **[What you delete](#what-you-delete-when-you-switch)** · **[API Docs](https://docs.rs/ripht)** · **[Crates](#crates--features)**

</div>

Your PHP app keeps its Composer layout and `public/index.php`. Ripht links PHP's embed SAPI directly into a Rust binary—giving you in-process tests, typed Rust classes inside PHP, held SSE streams, shared host state, and production call trees with nothing else to run. **Ripht is in beta** (pre-1.0), so public APIs can still change between releases.

---

## Install

Installers pull the latest release and set up `ripht` and a drop-in `php` in `~/.ripht/bin`, plus a default static PHP 8.5 build under `~/.ripht`.

**macOS & Linux**

```sh
curl -fsSL https://github.com/riphtstack/ripht/releases/latest/download/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://github.com/riphtstack/ripht/releases/latest/download/install.ps1 | iex
```

**Run a PHP script or serve a Composer app** (no Rust required). Run the `PATH` line the installer prints, then:

```sh
ripht use 8.6          # downloads static PHP 8.6 on first use (no system PHP needed)
ripht run script.php   # run any standalone PHP file (no Composer required; or use `php script.php`)
ripht composer --working-dir=app install   # install the app's packages (Composer is included)
ripht serve ./app      # serve a Composer app on a PHP worker pool at http://127.0.0.1:8747
```

`ripht serve` needs a `composer.lock` in the app; `ripht composer install` writes one. On Windows, `ripht use` selects the PHP that Cargo links; `ripht run`, `php`, `ripht composer` and `ripht serve` use the version built into `ripht.exe`.

**Trace a script's function calls** (no Xdebug required):

```sh
ripht run --trace='App\*' --trace='PDO*' script.php
```

```text
--- Function trace (5 selected calls) ---
#0 [fiber 1, root] PDO::__construct (179459 ns)
#1 [fiber 1, root] App\findInvoice (102708 ns)
  #2 [fiber 1, parent #1] PDO::prepare (83625 ns)
  #3 [fiber 1, parent #1] PDOStatement::execute (10375 ns)
  #4 [fiber 1, parent #1] PDOStatement::fetch (2208 ns)
```

`App\*` selects your `App` namespace, and `PDO*` selects PHP's built-in `PDO` and `PDOStatement` classes. Add `--trace-exclude='App\Internal\*'` to leave out part of what you selected. `ripht run` prints the tree on stderr, and `--trace='*'` selects every call and prints the first 200. [Seeing what PHP did →](https://github.com/riphtstack/ripht/blob/main/docs/observing.md)

**Or add Ripht to a Rust project:**

```sh
cargo add ripht --features serve,native
ripht use 8.5
```

The installer and `ripht use` configure the managed static PHP prefix, so `cargo build` and `cargo install ripht-cli --version '>=0.4.0-beta.0'` find it. On Windows, run `ripht use 8.5` inside the Cargo project before building; before `cargo install`, run `ripht use 8.5 --global` and set `$env:RUSTFLAGS = '-C target-feature=+crt-static'`. Set `RIPHT_PHP_SAPI_PREFIX` only when you want to override that with your own custom static PHP build. Step-by-step walkthrough: [Tutorial →](https://github.com/riphtstack/ripht/blob/main/docs/tutorial.md)

---

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://github.com/riphtstack/ripht/raw/HEAD/assets/architecture-dark.svg?sanitize=true">
  <source media="(prefers-color-scheme: light)" srcset="https://github.com/riphtstack/ripht/raw/HEAD/assets/architecture-light.svg?sanitize=true">
  <img alt="Before and after architecture: nginx or Apache, FastCGI, PHP-FPM, and separate PHP installs collapsed into one Ripht executable" src="https://github.com/riphtstack/ripht/raw/HEAD/assets/architecture-light.svg?sanitize=true" width="100%">
</picture>

*The four PHP workers shown above are for illustration—the pool size is configurable via `.workers(n)` (or `--workers` / `ripht.toml`).*

## PHP included — versions & extensions out of the box

- **Multiple PHP versions, auto-managed:** `ripht use 8.4`, `8.5`, or `8.6` downloads that prebuilt static PHP runtime on first use—no system PHP install needed—pins it in `ripht.toml`, and configures Cargo to link it (override with `RIPHT_PHP_SAPI_PREFIX` for a custom build).
- **Common extensions built in:** Ships with `bcmath`, `curl`, `gd`, `intl`, `mbstring`, `pdo_mysql`, `pdo_pgsql`, `pdo_sqlite`, `redis`, `sodium`, `zip` (not in the Windows PHP 8.6 build), and more (`ripht ext list`). Need a custom extension set on macOS or Linux? Build one with `ripht build craft.yml --spc /path/to/static-php-cli --use`.
- **Drop-in `php` command:** `php -r`, `php -S`, console scripts, and `ripht run --trace=...` all follow the version selected by `ripht use` on macOS and Linux. On Windows, `php.exe`, `ripht run` and `ripht serve` use the PHP built into `ripht.exe`.

---

## Six things you can build today

### 1. Call your PHP app inside `cargo test`

No Docker, no PHP-FPM, no port to bind. `send()` runs `public/index.php` inside the test process.

```rust
#[test]
fn invoice_endpoint_returns_json() -> ripht::Result<()> {
    let response = ripht::App::discover("app")?.get("/invoices/42").send()?;
    assert_eq!(response.status(), 200);
    assert!(response.text().contains("\"id\":42"));
    Ok(())
}
```

[Calling PHP from Rust →](https://github.com/riphtstack/ripht/blob/main/docs/calling-php.md)

---

### 2. Hand PHP a real Rust class

Expose a Rust struct with typed constructors, methods, and static methods (`native`). PHP calls `new Quote(...)`, `php_declaration()` returns a stub for your IDE, and Rust drops each value when PHP frees its object, at the end of the request at the latest.

```rust,no_run
use ripht::{App, PhpNamespace};

struct Quote {
    customer: String,
    cents: i64,
}

fn main() -> ripht::Result<()> {
    let quote = PhpNamespace::new("Acme\\Native")?
        .class::<Quote>("Quote")?
        .constructor(["customer"], |customer: &str| Quote {
            customer: customer.to_owned(),
            cents: 0,
        })?
        .method("addCents", ["amount"], |quote: &mut Quote, amount: i64| quote.cents += amount)?
        .method("total", [], |quote: &Quote| format!("{}: {:.2}", quote.customer, quote.cents as f64 / 100.0))?
        .static_method("currency", [], || "USD")?;

    let app = App::discover("app")?.classes([quote])?;
    let response = app.get("/quote").send()?;
    print!("{}", response.text());
    Ok(())
}
```

```php
<?php

use Acme\Native\Quote;

$quote = new Quote('Cedar Cable');
$quote->addCents(38_900);
echo $quote->total(), ' ', Quote::currency(), "\n";
```

Need a standalone function instead of a class? You can expose individual Rust closures directly into PHP too.
[Rust functions and classes in PHP →](https://docs.rs/ripht/latest/ripht/struct.PhpClass.html) · [Runnable example (`php_classes.rs`) →](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/php_classes.rs)

---

### 3. Move routes from PHP to Rust, one at a time

One port, one binary, zero reverse-proxy rules. `.workers(4)` runs a fixed pool of isolated PHP worker processes that share OPcache and automatically replace a crashed worker. `.router_transform(...)` lets you mount async Rust handlers or middleware right in front of that pool (`serve`).

```mermaid
flowchart LR
    req["HTTP Request"] --> router{"Rust Router"}
    router -->|"/api/search"| rust["Rust handler (async)"]
    router -->|"everything else"| pool["PHP worker pool"]
```

```rust,no_run
use ripht::App;
use ripht::advanced::extension::routing;

fn main() -> ripht::Result<()> {
    App::discover("app")?
        .serve("127.0.0.1:8747")
        .workers(4)
        // Intercept /api/search in Rust; every other path falls through to the PHP worker pool.
        .router_transform(|router| router.route("/api/search", routing::get(|| async { "fast path" })))
        .run()
}
```

Already running your own Axum server? You can mount Ripht's worker pool as a fallback behind your existing routes—see [PHP inside another server →](https://docs.rs/ripht/latest/ripht/struct.AppPool.html).

---

### 4. Persistent, non-blocking SSE streams

With held streams (`serve`, `native`), PHP authorizes the connection, names a channel, and returns immediately. The Rust host holds the persistent stream open without tying up a PHP worker—so any PHP worker (or Rust task) can emit events to that established connection whenever work happens, without maintaining the stream itself. Both `.workers(n)` and stream limits (`HeldStreams::default()`, 10,000 concurrent streams by default) are configurable.

```mermaid
sequenceDiagram
    participant C as Client (EventSource)
    participant R as Ripht Host (Rust)
    participant P as PHP Worker
    C->>R: GET /updates.php
    R->>P: Dispatch request
    P-->>R: 200 text/event-stream + Ripht-Stream: orders
    Note over P: Script ends, worker takes the next request
    R-->>C: Connection held open (non-blocking)
    P->>R: publish('orders', $json, event: 'paid')
    R-->>C: event: paid / data: {...}
```

```rust,no_run
use ripht::{App, HeldStreams};

fn main() -> ripht::Result<()> {
    App::discover("app")?
        .serve("127.0.0.1:8747")
        .workers(4)
        .held_streams(HeldStreams::default())
        .run()
}
```

```php
<?php // public/updates.php — authorizes, grants, exits
header('Content-Type: text/event-stream');
header('Ripht-Stream: orders');
echo "retry: 3000\n\n";
```

```php
<?php // public/notify.php — fans out to every listener
use function Ripht\Stream\Native\publish;
$delivered = publish('orders', json_encode(['id' => 42]), event: 'paid');
```

**Publish from Rust too.** Inside a Tokio program, `.start().await?` returns a `server` handle you can publish through directly:

```rust,no_run
use std::error::Error;
use ripht::{App, HeldStreams, ShutdownRequest, StreamMessage};

fn main() -> Result<(), Box<dyn Error>> {
    let app = App::discover("app")?;
    // Worker processes re-run main(); hand them off before starting Tokio.
    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }
    tokio::runtime::Runtime::new()?.block_on(async {
        let server = app
            .serve("127.0.0.1:8747")
            .workers(4)
            .held_streams(HeldStreams::default())
            .start()
            .await?;

        let delivered = server
            .streams()
            .publish("orders", StreamMessage::new(r#"{"id":42}"#).event("paid"))?;
        println!("sent to {delivered} listener(s)");

        tokio::signal::ctrl_c().await?;
        server.shutdown(ShutdownRequest::graceful().build()?).await?;
        Ok(())
    })
}
```

[Held streams →](https://github.com/riphtstack/ripht/blob/main/docs/serving.md#held-streams)

---

### 5. Share pools, caches, and secrets across every worker

PHP workers stay isolated per process. A `Capability::HostCall` handler runs once in the Rust host process on Tokio (`serve`, `native`), so every worker shares one connection pool, counter, or signing key PHP never reads.

```rust,no_run
use std::sync::atomic::{AtomicU64, Ordering};
use ripht::App;
use ripht::advanced::extension::{Bytes, HostCall};
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion,
};

// Shared state lives once in the Rust host process—every PHP worker hits this same value.
// Swap AtomicU64 for a DB connection pool, cache, or signing key PHP never sees.
static VISITS: AtomicU64 = AtomicU64::new(0);

struct Visits;

impl Extension for Visits {
    fn descriptor(&self) -> ExtensionDescriptor {
        let name = ExtensionName::new("visits").expect("valid name");
        // Declaring HostCall tells Ripht to wire the worker-to-host RPC bridge.
        ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0)).declares(Capability::HostCall)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        // Runs asynchronously in the host process whenever PHP invokes call('visits').
        registry.host_calls()?.register("visits", |_call: HostCall| async {
            let count = VISITS.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(Bytes::from(count.to_string()))
        })
    }
}

fn main() -> ripht::Result<()> {
    // Register the same extension closure before run() so the host and every worker agree.
    let app = App::discover("app")?.extensions(|| ExtensionSet::new().add(Visits).build());
    app.serve("127.0.0.1:8747").workers(4).run()
}
```

```php
<?php
use function Ripht\Host\Native\call;
echo call('visits'); // "1", "2", ... across all 4 workers
```

Need worker-local background work or raw streaming bytes? Extensions also register offload jobs and duplex sockets.
[Host calls, offload jobs & duplex channels →](https://github.com/riphtstack/ripht/blob/main/docs/extending.md)

---

### 6. Low-overhead production call trees

Start the tracer on 1 of 4 workers and sample 1-in-10 requests. Untraced workers pay nothing; traced requests record microsecond call trees across PHP, built-ins, and your Rust code.

```rust,no_run
use std::num::NonZeroU32;
use ripht::execution::TracePatterns;
use ripht::{App, TraceSample};

fn main() -> ripht::Result<()> {
    let patterns = TracePatterns::new()
        .include("App\\*")
        .include("PDO::*")
        .include("PDOStatement::*")
        .include("Acme\\Native\\*")
        .capture_types(true);

    let one_in_ten = NonZeroU32::new(10).expect("non-zero");
    App::discover("app")?
        .trace(patterns)
        .serve("127.0.0.1:8747")
        .workers(4)
        .traced_workers(1)
        .trace_sample(TraceSample::one_in(one_in_ten))
        .run()
}
```

Captured call tree (delivered via `HostFact::RequestTraced` on `server.control().subscribe_facts()`, or printed directly by `ripht run --trace=...`):

```text
App\Checkout::submit 412 µs
  PDO::prepare 18 µs
  PDOStatement::execute 290 µs
  Acme\Native\Quote::total 4 µs
```

You can also sample by incoming W3C `traceparent` header, export span timestamps, inspect observed argument and return kinds, or update trace patterns live without restarting.

Try it live: `cargo run -p ripht --features serve --example observe_served_traces` (or `trace_in_process` with `--features app,run`, and `function_tracing` in `ripht-php-sapi`).
[Seeing what PHP did →](https://github.com/riphtstack/ripht/blob/main/docs/observing.md)

---

## More out of the box

| Capability | What you get | Learn more |
|---|---|---|
| **Isolated PHP worker pool** | Fixed pool of `n` worker processes sharing OPcache under `Fork`, automatic crash replacement, request recycling, and `kill -HUP` rolling reloads that keep the listener open; with two or more workers, at least one keeps serving | [Serving & reloading →](https://github.com/riphtstack/ripht/blob/main/docs/serving.md#reloading-workers) |
| **Terminal UI & prompts** | `ripht-console` + `ripht-terminal` provide themed tables, trees, spinners, progress bars, and interactive prompts with plain text down pipes | [`ripht-console` gallery →](https://github.com/riphtstack/ripht/blob/main/crates/ripht-console/examples/gallery.rs) |
| **Composer included** | `ripht composer install` works on a machine without PHP and Composer. With the `composer` feature, your own program runs Composer on the PHP inside it | [Run Composer →](https://github.com/riphtstack/ripht/blob/main/docs/php-command.md#run-composer) |
| **Single-binary shipping** | `ripht use 8.4 && cargo build --release` links PHP statically against only system libraries—no PHP needed on the server | [Shipping →](https://github.com/riphtstack/ripht/blob/main/docs/shipping.md) |
| **Parse PHP with no PHP installed** | With `cargo add ripht --no-default-features --features app,ast`, `App::discover("app")?.index()?` indexes classes, methods, functions, and references without linking PHP (macOS and Linux) | [Reading PHP source →](https://github.com/riphtstack/ripht/blob/main/docs/reading-source.md) |

---

## What you delete when you switch

| nginx / Apache / PHP-FPM | Ripht |
|---|---|
| `listen 8747;` + `try_files` | `app.serve("127.0.0.1:8747")` (discovers `public/index.php` from `composer.json`) |
| `gzip_static` / brotli config | Serves precompressed `.br`, `.gz`, and `.zst` siblings automatically |
| `pm = static`, `pm.max_children = n` | `.workers(n)` isolated PHP worker processes sized to CPU cores or workload, sharing OPcache under `Fork` |
| `pm.max_requests`, `request_terminate_timeout` | `.max_requests(500)` and `.request_timeout(Duration::from_secs(30))` |
| `systemctl reload php-fpm` | `kill -HUP` rolls workers one by one |
| FastCGI socket + system PHP install | Direct worker bridge + statically linked PHP inside your binary |

Put a TLS-terminating proxy (Caddy, nginx, or a load balancer) in front, or pass a TLS `Acceptor` directly to Ripht.
[Full nginx & PHP-FPM migration guide →](https://github.com/riphtstack/ripht/blob/main/docs/migrating-from-nginx-fpm.md)

---

## Crates & features

Depend on `ripht`; it re-exports everything an application needs behind feature flags.

| Feature | Enables |
|---|---|
| `app`, `ast`, `env`, `run`, `runtime` *(default)* | Discovery, source indexing, layered env vars, embedded PHP execution |
| `serve` | HTTP host, worker pool, static files, held SSE, Rust routes beside PHP |
| `native` | Rust functions & classes in PHP, offload jobs, duplex sockets, host calls (with `serve`) |
| `transform` | Edits to PHP files as PHP compiles them (`App::transform`) |
| `embed` | Unpacking an embedded PHP app at runtime (`App::embedded`, `include_app!`; macOS and Linux, included in `serve`) |
| `build` | Packing the PHP app into your executable (`AppEmbedder`, `embed_app`), PHP build recipes, app bundles (macOS and Linux) |
| `composer` | [Composer inside your program](https://github.com/riphtstack/ripht/blob/main/docs/php-command.md#composer-in-your-own-program), on the PHP it carries (`Composer::in_dir`; also in `full`) |
| `full` | All public capabilities (macOS and Linux) |

| Crate | Role |
|---|---|
| [`ripht`](https://github.com/riphtstack/ripht/tree/main/crates/ripht) | Public facade: `App`, serving, native functions/classes, tracing, extensions |
| [`ripht-php-sapi`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-sapi) | Low-level embed SAPI engine, requests, streaming, tracing |
| [`ripht-host`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-host) | HTTP host, worker pool, held streams, process events |
| [`ripht-app`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-app) | Composer discovery, `ripht.toml`, layered environment variables |
| [`ripht-php-ast`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-ast) | PHP source parser and reference index (no PHP required) |
| [`ripht-composer`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-composer) | The `composer.phar` that Ripht carries |
| [`ripht-cli`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-cli) | The `ripht` and drop-in `php` commands |
| [`ripht-console`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-console) · [`ripht-terminal`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-terminal) | Terminal rendering, prompts, and raw input |

Internal bridge and build crates are mapped in [How Ripht works →](https://github.com/riphtstack/ripht/blob/main/docs/how-it-works.md).

---

## Platform, limits & license

- **Targets:** Release builds ship for macOS and Linux (glibc) on arm64 and x86_64, and Windows x86_64 (`ripht app`, `build`, `builds`, `add`, `remove`, `clean`, and `spc` are macOS/Linux only).
- **Requirements:** Rust 1.96+ to build. Non-thread-safe PHP at or above `8.4.29`, `8.5.14`, or `8.6.1` on its branch.
- **Status & limits:** Pre-1.0 beta—public APIs may change. WebSockets, automatic TLS certificate management, and hot-reloading Rust code aren't built yet ([Limits →](https://github.com/riphtstack/ripht/blob/main/docs/limits.md)).
- **License:** `ripht` and `ripht-host` are `MIT AND PHP-3.01`. `ripht-php-sapi` is `MIT AND PostgreSQL AND PHP-3.01` ([vendored `ps_title.c`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c)). `ripht-composer` is `MIT AND BSD-3-Clause AND MPL-2.0`: ship its [LICENSES.txt](https://github.com/riphtstack/ripht/blob/main/crates/ripht-composer/LICENSES.txt) with a program that uses the `composer` feature. See [LICENSE](https://github.com/riphtstack/ripht/blob/main/LICENSE) and [LICENSE-PHP](https://github.com/riphtstack/ripht/blob/main/LICENSE-PHP).
