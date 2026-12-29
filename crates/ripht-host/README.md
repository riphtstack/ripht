# ripht-host

[![Crates.io](https://img.shields.io/crates/v/ripht-host)](https://crates.io/crates/ripht-host)
[![docs.rs](https://docs.rs/ripht-host/badge.svg)](https://docs.rs/ripht-host)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**The PHP-first HTTP host and isolated worker pool powering Ripht—safe static files, persistent non-blocking SSE, rolling worker reloads, and graceful shutdown as a library.**

> Most applications should depend on [`ripht`](https://github.com/riphtstack/ripht) (which wraps this crate behind `App::serve`). Use `ripht-host` directly when you are embedding the host runtime or worker pool into your own Rust server. Pre-1.0 beta.

---

## How a request flows

```mermaid
flowchart LR
    req["HTTP Request"] --> route{"Static file?"}
    route -->|"yes (.br / .gz / .zst)"| static["Stream asset safely"]
    route -->|"no (PHP route)"| pool["PHP worker pool (n workers)"]
    pool --> response["Response / persistent SSE"]
    pool --> facts["Access & trace facts"]
```

Static requests never touch PHP. Dynamic requests run on a fixed pool of isolated PHP workers that restart automatically if one crashes.

---

## Userland building blocks

### Serve static files safely

`ServeResolver` handles precompressed siblings (`.br`, `.gz`, `.zst`), range requests, conditional headers, blocks hidden files like `/.env` (including through symlinks), and rejects symlinks that point outside `public/`.

```rust,no_run
use std::path::Path;
use axum::http::{HeaderMap, Method};
use ripht_host::{ResolverConfig, ServePlan, ServeRequest, ServeResolver, static_response};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let resolver = ServeResolver::new(Path::new("."), &ResolverConfig::default())?;
    let request = ServeRequest::get("/app.css").accept_encoding("gzip");

    match resolver.resolve(&request) {
        ServePlan::StaticFile(plan) => {
            let response = static_response(plan, &Method::GET, &HeaderMap::new()).await?;
            println!("served static: {}", response.status());
        }
        ServePlan::PhpFrontController(plan) => {
            println!("forward to PHP: {}", plan.script_name);
        }
        other => println!("handled as: {other:?}"),
    }
    Ok(())
}
```

### Size and protect your PHP worker pool

Configure `n` isolated workers (sized to your CPU cores or workload), queue depth, request timeout, recycle threshold, restart policy, and optional RSS memory caps:

```rust,no_run
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;
use ripht_host::{PoolConfig, RestartPolicy, WorkerCount, WorkerMemoryPolicy};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let workers = WorkerCount::Fixed(NonZeroU32::new(4).expect("non-zero"));
    let pool = PoolConfig::builder(workers)
        .queue(NonZeroU32::new(64).expect("non-zero"))
        .max_requests(NonZeroU32::new(500).expect("non-zero"))
        .request_timeout(Duration::from_secs(30))
        .restart(RestartPolicy::OnCrash)
        .worker_memory(WorkerMemoryPolicy::new(
            NonZeroU64::new(256 * 1024 * 1024).expect("non-zero"),
            Duration::from_secs(1),
        )?)
        .build()?;

    println!("configured queue limit: {}", pool.queue());
    Ok(())
}
```

### Serving, persistent SSE, and rolling reloads

- **Worker-backed HTTP routing:** `host_router` and `HostRuntime` connect Axum routes to your PHP workers; see [`examples/echo_host.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-host/examples/echo_host.rs) for a complete server with `/_ripht/status` and graceful Ctrl-C shutdown.
- **Persistent, non-blocking SSE:** `HeldStreams` keeps client event streams open in Rust after PHP authorizes them so workers return immediately. Guide: [Held streams →](https://github.com/riphtstack/ripht/blob/main/docs/serving.md#held-streams)
- **Live reloads & events:** `RollRequest` replaces workers one by one with the listener open; with two or more workers, at least one keeps serving. `HostFact` publishes request completions, worker exits, and traces. Guide: [Seeing what PHP did →](https://github.com/riphtstack/ripht/blob/main/docs/observing.md)

The library installs no `SIGINT`, `SIGTERM` or `SIGHUP` handler—wire Ctrl-C or `SIGTERM` to `ShutdownRequest` in your binary so child workers drain and exit cleanly.

---

## Feature flags

| Feature | Default | Adds |
| --- | --- | --- |
| `http` | yes | HTTP routing, static assets, worker pool, held SSE, shutdown |
| `php-build` | no | Loading validated PHP builds (implies `http`) |
| `watch` | no | Filesystem change watching and batching |

Need only process supervision without HTTP? Disable default features (`default-features = false`) to use `process` (plus `managed_service` and `service_endpoint` on Unix, and `process::events::ProcessEventWait` on macOS and Linux) without the HTTP dependencies.

---

## Runnable examples

Every example links a static PHP build, `echo_host` included. Set `RIPHT_PHP_SAPI_PREFIX` to its [PHP prefix](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/README.md#getting-a-php-prefix) and run them from the workspace root.

| Example | Command | Shows |
| --- | --- | --- |
| [`static_serve.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-host/examples/static_serve.rs) | `cargo run -p ripht-host --example static_serve` | Safe static asset delivery, gzip negotiation, PHP fallback |
| [`pool_tuning.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-host/examples/pool_tuning.rs) | `cargo run -p ripht-host --example pool_tuning` | Worker pool policies and validation errors |
| [`echo_host.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-host/examples/echo_host.rs) | `cargo run -p ripht-host --example echo_host` | Worker-backed HTTP host, status route, graceful shutdown |
| [`php_host.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-host/examples/php_host.rs) | `cargo run -p ripht-host --example php_host` | Hosting a PHP application directly |
| [`managed_service.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-host/examples/managed_service.rs) | `cargo run -p ripht-host --example managed_service` | Supervising a managed child service |

---

## License

`MIT AND PHP-3.01`. See [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE) and [`LICENSE-PHP`](https://github.com/riphtstack/ripht/blob/main/LICENSE-PHP).
