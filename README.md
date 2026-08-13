# ripht-host

`ripht-host` is the PHP-first host library and `ripht` developer CLI. Use the CLI to build or inspect an immutable Consumer/SPC runtime bundle, validate an application's locked Composer platform through the selected runtime, and serve the application; use the library when embedding the host into another Rust binary.

The private `ripht-php-worker` bridge owns the framed worker protocol and request/response projection. Applications depend on the host surface; they do not need to implement the worker wire protocol.

The crate is pre-1.0. The worker bridge remains an implementation-facing companion crate while the PHP host surface stabilizes.

The source checkout keeps the three Ripht packages as siblings:

```text
Ripht/
├─ ripht-host/       # public PHP host library and CLI
├─ ripht-php-sapi/   # public embedded-PHP/SAPI boundary
└─ ripht-php-worker/ # private framed worker bridge
```

`RIPHT_SOURCE` points at this parent directory. Consumer stages all three packages independently; the worker is not a third published product.

## API stability

| Surface | Status |
| --- | --- |
| Static file serving + `ServeResolver` policy | Supported |
| Worker pool, supervision, framed protocol | Alpha, may change |
| `RuntimeAdapter` + `PhpResponseEvent` seam | Experimental |
| Status route (`HostRouterConfig::with_status_path`) | Opt-in, off by default |

## Choose the job

```text
HTTP request
├─ static asset ───────► ServeResolver ──► static_response ──► client
│
└─ dynamic request ────► host_router ────► RuntimeAdapter::project
                                                    │
                                                    ▼
                                             HostRuntime
                                                    │
                                                    ▼
                                            worker process pool
```

## Use the CLI

`ripht runtime build` delegates to a compatible Consumer binary that exposes the `build` command. Consumer composes its own server/runtime sources with the explicit Ripht source root; the output path is made absolute before delegation, so Consumer and Ripht select the same runtime store.

```bash
export CONSUMER_SOURCE=/path/to/Consumer/libs/consumer
export RIPHT_SOURCE=/path/to/Ripht
cargo run --bin ripht -- runtime build --consumer-bin consumer --source "$CONSUMER_SOURCE" --ripht-source "$RIPHT_SOURCE" --output .ripht/runtime --name default --allow-dirty
```

`--allow-dirty` is for local development only. It permits unreproducible source checkouts; omit it when the runtime must be reproducible from clean inputs.

The resulting store is `.ripht/runtime/default/current`. On `runtime build`, `--php-bin`, `--composer-bin`, `--cargo-bin`, `--rustc-bin`, and `--spc-bin` override provider tools; `--no-cache` forces a clean SPC source/buildroot. Ripht requires Consumer's machine-readable runtime-build capability contract, so an older Consumer binary fails before any build work starts.

```bash
cargo run --bin ripht -- runtime --json --runtime-store .ripht/runtime/default
```

`--json` and `--runtime-store` apply to runtime inspection only. `runtime build` accepts its own build options and rejects inspection flags.

```bash
cargo run --locked --bin ripht -- doctor --runtime-store .ripht/runtime/default
```

```bash
cargo run --locked --bin ripht -- serve . --runtime-store .ripht/runtime/default
```

The runtime store must contain an immutable `current` generation with `ripht-runtime.json`, a worker, a PHP executable, and a validated embedded-PHP prefix containing `include/php/` (or the compatible `php/` layout), `lib/libphp.a`, and either `bin/php-config` or a staged link plan. Linker directives are derived from `php-config` when no plan is staged. A staged plan is read as `lib/ripht-link-plan.json`, falling back to `lib/consumer-link-plan.json`; when one is present, `ripht-runtime.json` must record its digest and the digest must match.

`doctor` checks the locked Composer platform through the bundle's PHP executable and executes a structural application probe through the same resolver and worker bridge used by `serve`. The default probe is `GET /`; use `--probe-path /health` to probe another origin-form path. Any completed PHP response is reported with its HTTP status, while execution, transport, timeout, abort, or cleanup failures fail the check. `serve` performs the same production Composer check before binding its listener.

The CLI uses `public` as the document root and `index.php` as the front controller. `--document-root` is relative to the application root; `--entry-script` is relative to that document root:

```bash
cargo run --locked --bin ripht -- serve . --document-root web --entry-script app.php --runtime-store .ripht/runtime/default
```

The same `--document-root` and `--entry-script` flags apply to `doctor`; `--probe-path` changes only the diagnostic request. A completed PHP execution with a 4xx or 5xx status still passes the structural probe; the status is reported for application-level interpretation.

### Read request logs

`serve` writes diagnostics to stderr. `--log-format auto` uses compact, human-readable lines on a terminal and JSON lines when stderr is piped; choose `--log-format compact` or `--log-format json` explicitly. `--log-level` overrides `RUST_LOG`; otherwise `RUST_LOG` is used, with `info` as the default.

```bash
cargo run --locked --bin ripht -- serve . --runtime-store .ripht/runtime/default --log-format compact --log-level ripht=debug
```

Each completed request emits one `ripht.access` event named `request.complete`. It includes a host request ID, method, path without query or fragment, route kind, status, duration, response bytes, and outcome. PHP execution fields are added when the worker reports them; request and PHP message text is never logged.

`response_bytes` counts body bytes pulled through Ripht's HTTP body boundary. It is not a socket-level byte counter. Outcomes distinguish normal completion, refusal, client close, sink failure, timeout, worker/projection failure, response-buffer exhaustion, cleanup failure, and host infrastructure failure.

### Check the Composer platform

When `composer.json` exists, Ripht requires `composer.lock` and runs Composer's lock-authoritative platform check. The default excludes development requirements; add `--dev` for a development check. `--composer-bin` overrides the Composer PHAR or script, otherwise Ripht resolves `composer` from `PATH`. The check never falls back to system PHP.

```bash
cargo run --locked --bin ripht -- ext check --runtime-store .ripht/runtime/default --app .
```

When `serve` fails its Composer preflight, compact and JSON diagnostics include a stable `reason_code` such as `composer_lock_missing`, `composer_not_found`, `composer_path_invalid`, `composer_spawn_failed`, `composer_exit_nonzero`, `composer_timeout`, or `composer_invalid_json`. Raw Composer stderr is not emitted by `serve`; use `ext check` or `doctor` for detailed diagnostics.

Add `--json` after `list` or `check` for the versioned `ripht.cli` response envelope. The envelope contains `schema`, `schema_version`, `command`, `ok`, `data`, and `error`; failed checks return a nonzero exit status while keeping the diagnostic in JSON.

```bash
cargo run --locked --bin ripht -- ext check --runtime-store .ripht/runtime/default --app . --json
```

```bash
cargo run --locked --bin ripht -- doctor --runtime-store .ripht/runtime/default --composer-bin /path/to/composer.phar
```

An application without `composer.json` reports Composer as `not_applicable` and can still pass the runtime, worker, and application-probe checks.

### Serve static assets

Use the resolver when the request should stay inside the public root. It handles front-controller fallthrough, hidden-file policy, symlink boundaries, ranges, validators, and precompressed representations.

```rust,no_run
use std::path::Path;

use axum::http::{HeaderMap, Method};
use ripht_host::{ResolverConfig, ServePlan, ServeRequest, ServeResolver, static_response};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let resolver = ServeResolver::new(Path::new("."), &ResolverConfig::default())?;
let request = ServeRequest::get("/assets/app.css").with_accept_encoding("br, gzip");

if let ServePlan::StaticFile(plan) = resolver.resolve(&request) {
    let response = static_response(plan, &Method::GET, &HeaderMap::new()).await?;
    println!("{}", response.status());
}
# Ok(())
# }
```

Run the complete version:

```bash
cargo run --example static_serve
```

Expected: `static serve ok`.

### Host a worker-backed application

`HostRuntime` starts exact worker processes; `host_router` maps dynamic requests into your `RuntimeAdapter`. The runnable example uses this same process boundary with an echo worker, so it needs no PHP installation.

```bash
cargo run --example echo_host
```

In another terminal:

```bash
curl 'http://127.0.0.1:9095/hello?x=1'
```

```bash
curl 'http://127.0.0.1:9095/_ripht/status'
```

Press Ctrl-C to drain the host and reap its workers.

### Tune the worker pool

Use `PoolConfig::builder` to make queueing and timeout policy explicit:

```rust,no_run
use std::num::NonZeroU32;
use std::time::Duration;

use ripht_host::{PoolConfig, RestartPolicy, WorkerCount, WorkerMemoryPolicy};

let memory = WorkerMemoryPolicy::new(
    std::num::NonZeroU64::new(256 * 1024 * 1024).expect("RSS limit"),
    Duration::from_secs(1),
)?;
let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::new(8).expect("workers")))
    .queue(NonZeroU32::new(32).expect("queue"))
    .request_timeout(Duration::from_secs(30))
    .max_requests(NonZeroU32::new(1_000).expect("max requests"))
    .restart(RestartPolicy::OnCrash)
    .worker_memory(memory)
    .build()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

Worker-memory supervision is disabled unless `.worker_memory(...)` is set. It
samples each direct worker process's RSS as a soft policy. An idle worker at or
above the limit is replaced immediately; an active worker at or above the
limit finishes its request and is replaced after `RequestDone`. Three
consecutive at-limit-or-above generations retire the slot instead of respawning
it. One bounded sampler owns the process-inspection state and never blocks the
supervisor's request or shutdown loop; overlapping samples are coalesced. Each
ready generation is registered with its parent PID and a platform process-
instance token. The token is checked before and after each memory read. A
missing registration or unavailable identity evidence is retried or fails open;
an identity mismatch is never rebound automatically. Repeated identical
unavailable observations are diagnosed at debug level after their first
warning. On Windows the metric is working-set memory; on Unix-like systems it
is the platform's resident-memory value. RSS is not PHP's `memory_limit` and
does not impose a hard operating-system memory ceiling.

Run the policy example:

```bash
cargo run --example pool_tuning
```

Expected: `pool tuning ok`.

## Host runtime

`HostRuntime` owns the validated worker pool, exact child processes and generations, bounded admission, concurrent request dispatch, recycling, crash recovery, status, and deadline-driven shutdown. `host_router` owns resolver dispatch, capability-safe static responses, sanitized refusal responses, and dynamic worker admission. Applications implement `RuntimeAdapter<DynamicRequest>` to project the resolved PHP request with `project_request` or their own host-owned payload and consume validated `PhpResponseEvent` values.

`HostRouterConfig` requires a nonzero dynamic request-body limit; there is no default request-body limit. Ordinary dynamic responses have a 128 MiB per-response cap, adjustable with `with_response_buffer_limit`. The router-wide aggregate budget defaults to that final per-response limit and can be overridden with `with_response_buffer_budget`; it measures logical body bytes retained by this `HostRouter`, fails fast with sanitized `503` responses when exhausted, and does not measure worker buffers, adapter retention, allocator capacity, process RSS, or another router's bodies. A non-`HEAD` response with a body-eligible `text/event-stream` content type uses the bounded streaming path and does not consume this ordinary-response budget; `HEAD`, `204`, `205`, and `304` responses retain their normal buffered/bodyless HTTP behavior. An optional, explicitly chosen absolute status path exposes sanitized JSON worker and queue state; no status route is installed by default.

The library installs no signal handlers. SIGTERM-to-drain wiring — catching a signal and calling `HostControl`/`HostRuntime::shutdown` — is owned by the consuming host process.

Worker processes inherit the host's stderr: worker diagnostics interleave the host's own stderr stream unframed. Route or capture at the process level if separation matters.

`PoolConfig::builder` defaults a 30-second per-request timeout. This is a host-level deadline that fires regardless of PHP's `max_execution_time` — whichever limit is lower wins, and when the host deadline fires the request fails and the worker is recycled. Set it above your PHP limit if you want PHP's own timeout semantics to surface; when the host deadline fires the client sees `504`. Admission queueing is bounded (default 64 per pool); requests beyond the queue are refused with `503` rather than held.

`ripht-php-worker` owns the concrete `PhpRequestFrame` projection and response-sink bridge. `ripht-php-sapi` owns the embedded PHP execution boundary. The host only coordinates those PHP-specific pieces with HTTP routing and worker lifecycle policy. Host callers use host-owned request and protocol error types; they do not import the private worker crate.

The Rust development source unit is the sibling tuple `ripht-php-sapi`,
`ripht-host`, and private `ripht-php-worker`. From the host checkout, run
`cargo xtask source-tuple` to create a temporary downstream consumer and prove
that Cargo resolves and checks all three sources. The bundled `php_host` and
`echo_host` binaries keep their worker bootstrap in private fixture modules;
application code uses the host-owned API surface.

Callers must await `HostRuntime::shutdown` before dropping the runtime. Rust has no asynchronous `Drop`; dropping a shutdown future does not guarantee that child processes have been reaped.

## Static requests

`ServeResolver` opens and retains a capability to the public-root boundary, then returns an opaque `StaticPlan` for eligible files. `static_response` opens the selected representation beneath that capability, evaluates HTTP preconditions and byte ranges against the open file, and streams the body asynchronously in bounded chunks. Path replacement cannot redirect the open outside the public root.

```rust,no_run
use std::path::Path;

use axum::http::{HeaderMap, Method};
use ripht_host::{ResolverConfig, ServePlan, ServeRequest, ServeResolver, static_response};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let resolver = ServeResolver::new(Path::new("."), &ResolverConfig::default())
    .expect("project contains the configured public root and PHP entry point");
let request = ServeRequest::get("/assets/app.css").with_accept_encoding("br, gzip;q=0.8");

if let ServePlan::StaticFile(plan) = resolver.resolve(&request) {
    let response = static_response(plan, &Method::GET, &HeaderMap::new()).await?;
    assert!(response.status().is_success());
}
# Ok(())
# }
```

## Examples

| Example | Use it for | Run |
|---|---|---|
| [`static_serve.rs`](examples/static_serve.rs) | Static assets, precompressed variants, and front-controller fallthrough | `cargo run --locked --example static_serve` |
| [`echo_host.rs`](examples/echo_host.rs) | A worker-backed host, status endpoint, and graceful Ctrl-C shutdown | `cargo run --locked --example echo_host` |
| [`php_host.rs`](examples/php_host.rs) | A whole PHP application from disk: static files, CodeIgniter-style auto-routing over plain controller classes kept outside the public root, and a single-file endpoint. Serves `examples/fixtures` unless given `--root`; add `--mode script-file` for the other serving shape | `RIPHT_PHP_SAPI_PREFIX=... cargo run --locked --example php_host` |
| [`pool_tuning.rs`](examples/pool_tuning.rs) | Queue, timeout, recycling, RSS supervision, and validation policy | `cargo run --locked --example pool_tuning` |

## Development

`ripht-host-smoke` is a protocol test fixture used by the integration tests and is excluded from the package. The `ripht` binary is included.

```bash
cargo test --locked
```

```bash
cargo clippy --locked --all-targets --all-features -- -D warnings
```

```bash
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
```

```bash
cargo check --locked --examples
```
