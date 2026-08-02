# ripht-server

`ripht-server` is a library, not a runnable server — `cargo install` yields no server binary. It is the reusable HTTP host boundary for embedded PHP applications: applications build a host process with it. The crate resolves public paths, streams static representations, defines framed worker messages, and manages bounded worker leases and shutdown state.

The published crate cannot execute PHP by itself. The PHP bridge lives in the unpublished `ripht-server-sapi` companion crate. What works today from crates.io: static file serving, resolver policy, worker-pool and framed-protocol primitives, and the `RuntimeAdapter` seam for wiring an application worker.

The crate is pre-1.0 and prepared for an alpha package release. Companion worker-side crates remain unpublished until their package boundary is finalized.

## API stability

| Surface | Status |
| --- | --- |
| Static file serving + `ServeResolver` policy | Supported |
| Worker pool, supervision, framed protocol | Alpha, may change |
| `RuntimeAdapter` seam | Experimental |
| Status route (`HostRouterConfig::with_status_path`) | Opt-in, off by default |

## Host runtime

`HostRuntime` owns the validated worker pool, exact child processes and generations, bounded admission, concurrent request dispatch, recycling, crash recovery, status, and deadline-driven shutdown. `host_router` owns resolver dispatch, capability-safe static responses, sanitized refusal responses, and dynamic worker admission. Applications implement `RuntimeAdapter<DynamicRequest>` to project the generic HTTP request plus validated PHP plan into a serializable worker payload and consume validated response frames.

`HostRouterConfig` requires a nonzero dynamic request-body limit; there is no default request-body limit. Ordinary (non-streaming) dynamic responses are buffered with a 128 MiB default cap, adjustable with `with_response_buffer_limit`. An optional, explicitly chosen absolute status path exposes sanitized JSON worker and queue state; no status route is installed by default.

The library installs no signal handlers. SIGTERM-to-drain wiring — catching a signal and calling `HostControl`/`HostRuntime::shutdown` — is owned by the consuming host process.

Worker processes inherit the host's stderr: worker diagnostics interleave the host's own stderr stream unframed. Route or capture at the process level if separation matters.

`PoolConfig::builder` defaults a 30-second per-request timeout. This is a host-level deadline that fires regardless of PHP's `max_execution_time` — whichever limit is lower wins, and when the host deadline fires the request fails and the worker is recycled. Set it above your PHP limit if you want PHP's own timeout semantics to surface; when the host deadline fires the client sees `504`. Admission queueing is bounded (default 64 per pool); requests beyond the queue are refused with `503` rather than held.

PHP `WebRequest` mapping and generalized `ResponseSink` behavior are intentionally outside this layer. They remain separate roadmap contracts built on the generic adapter boundary.

Callers must await `HostRuntime::shutdown` before dropping the runtime. Rust has no asynchronous `Drop`; dropping a shutdown future does not guarantee that child processes have been reaped.

## Static requests

`ServeResolver` opens and retains a capability to the public-root boundary, then returns an opaque `StaticPlan` for eligible files. `static_response` opens the selected representation beneath that capability, evaluates HTTP preconditions and byte ranges against the open file, and streams the body asynchronously in bounded chunks. Path replacement cannot redirect the open outside the public root.

```rust,no_run
use std::path::Path;

use axum::http::{HeaderMap, Method};
use ripht_server::{ResolverConfig, ServePlan, ServeRequest, ServeResolver, static_response};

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

- [`static_serve.rs`](examples/static_serve.rs) - Resolver policy + streamed static delivery, precompressed negotiation included
- [`echo_host.rs`](examples/echo_host.rs) - The full host: `HostRuntime` + worker pool + framed protocol, with a self-spawned echo worker (no PHP needed)
- [`pool_tuning.rs`](examples/pool_tuning.rs) - `PoolConfig::builder` profiles and validation

Run any of them with `cargo run --example <name>`.

## Development

`ripht-server-smoke` is a protocol test fixture used by the integration tests; it is excluded from the published package.

```bash
cargo test --locked
```

```bash
cargo clippy --locked --all-targets --all-features -- -D warnings
```

```bash
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
```
