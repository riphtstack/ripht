# ripht-server

`ripht-server` is the reusable HTTP host boundary for embedded PHP applications. It resolves public paths, streams static representations, defines framed worker messages, and manages bounded worker leases and shutdown state.

The crate is pre-1.0 and prepared for an alpha package release. Companion worker-side crates remain unpublished until their package boundary is finalized.

## Host runtime

`HostRuntime` owns the validated worker pool, exact child processes and generations, bounded admission, concurrent request dispatch, recycling, crash recovery, status, and deadline-driven shutdown. `host_router` owns resolver dispatch, capability-safe static responses, sanitized refusal responses, and dynamic worker admission. Applications implement `RuntimeAdapter<DynamicRequest>` to project the generic HTTP request plus validated PHP plan into a serializable worker payload and consume validated response frames.

`HostRouterConfig` requires a nonzero dynamic body limit. An optional, explicitly chosen absolute status path exposes sanitized JSON worker and queue state; no status route is installed by default.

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

## Development

```bash
cargo test --locked
```

```bash
cargo clippy --locked --all-targets --all-features -- -D warnings
```

```bash
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
```
