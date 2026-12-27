#![warn(missing_docs)]

//! HTTP server, static file delivery, PHP worker pool, and process supervision
//! for embedded PHP applications.
//!
//! `ripht-host` is the library layer behind Ripht's HTTP server. It replaces
//! the usual nginx + PHP-FPM + FastCGI stack inside one Rust binary: it
//! listens for HTTP/1.1 and HTTP/2, serves static files directly from disk,
//! runs PHP scripts in a pool of isolated worker processes, holds long-lived
//! Server-Sent Events streams without tying up PHP workers, and publishes
//! structured request completions and PHP function traces.
//!
//! If you are building an application and want sensible defaults with minimal
//! setup, start with the `ripht` crate (`App::serve`). Use `ripht-host`
//! directly when you are embedding a custom host, wiring your own
//! `RuntimeAdapter`, or using the standalone process-supervision modules.
//!
//! # Crate features
//!
//! - `http` (enabled by default): HTTP routing, static assets, worker-pool
//!   supervision, rolling reloads, held SSE streams, host calls, and graceful
//!   shutdown.
//! - `runtime-bundle` (macOS, Linux, and Windows; implies `http`): loads and
//!   verifies immutable PHP runtime bundles via `PhpBuild`.
//! - `watch`: filesystem change watching via the `watch` module.
//!
//! With `default-features = false`, this crate compiles only the process layer
//! ([`process`], and on Unix `child_output`, `managed_service`, and
//! `service_endpoint`, plus `watch` behind its own feature) with no HTTP
//! dependencies.
#![cfg_attr(
    feature = "http",
    doc = r##"
# How a request flows through the host

```text
HTTP request
  ├─ mounted Rust route ──► RouteMount (axum Router) ──────────────► client
  ├─ static file ─────────► ServeResolver ──► static_response ─────► client
  └─ PHP script ──────────► host_router ────► RuntimeAdapter
                                                   │
                                                   ▼
                                              HostRuntime
                                                   │
                                                   ▼
                                         fixed PHP worker pool
```

Each PHP worker runs one request at a time in a clean PHP request state
(globals, statics, and `define()`d constants do not carry across requests),
matching PHP-FPM. Under [`ProcessModel::Fork`] (the Unix default), workers
fork from one template process that starts PHP once, so all workers share
one warm OPcache. A worker that crashes is replaced automatically while the
rest of the pool keeps serving.

# Coming from nginx and PHP-FPM

| nginx / PHP-FPM | `ripht-host` |
|---|---|
| `listen 8747;` | [`ServerBuilder::bind`] or [`ServerBuilder::listener`] |
| `root /srv/app/public;` + `try_files` | [`ResolverConfig`] and [`ServeResolver`] |
| `gzip_static on;` | Precompressed `.br`, `.gz`, and `.zst` siblings via [`PrecompressedEncoding`] |
| `pm = static`, `pm.max_children = 4` | [`PoolConfig::builder`] with [`WorkerCount::Fixed`] |
| `pm.max_requests = 500` | [`PoolConfigBuilder::max_requests`] (default `500`) |
| `request_terminate_timeout = 30s` | [`PoolConfigBuilder::request_timeout`] (default `30s`; answers `504` on timeout) |
| `listen.backlog` | [`PoolConfigBuilder::queue`] (default `64`; answers `503` when full) |
| `systemctl reload php-fpm` | [`ServerControl::roll_workers`] with [`RollRequest`] |
| `pm.status_path` / slowlog | [`HostRouterConfig::status_route`], [`ServerControl::snapshot`], [`HostFact`] |
| TLS termination | [`Acceptor`] via [`ServerBuilder::acceptor`], or a reverse proxy with [`TrustedProxies`] |

# Where to start

- **Run a full HTTP + PHP server**: configure [`PoolConfig`],
  [`ServeResolver`], and [`HostRouterConfig`], then build and start a
  [`ServerBuilder`] to get a [`RunningServer`].
- **Mount PHP inside your own axum server**: build an unbound
  [`ServerBuilder::unbound`] and call [`ServerBuilder::start_pool`] to get a
  [`PhpPool`] and Tower-compatible [`PhpService`].
- **Serve static files directly**: resolve a [`ServeRequest`] with
  [`ServeResolver`] and turn a [`ServePlan::StaticFile`] into an HTTP response
  with [`static_response`].
- **Push live updates over SSE**: enable [`HostRouterConfig::held_streams`]
  with [`HeldStreams`] and publish messages through [`StreamHub`].
- **Observe requests and PHP traces**: subscribe to [`HostFact`] events with
  [`ServerControl::subscribe_facts`] or poll [`ServerControl::snapshot`].

## Static file resolution example

```rust,no_run
use std::path::Path;

use axum::http::{HeaderMap, Method};
use ripht_host::{
    ResolverConfig, ServePlan, ServeRequest, ServeResolver, static_response,
};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let resolver = ServeResolver::new(Path::new("."), &ResolverConfig::default())?;
let request = ServeRequest::get("/assets/app.css");

if let ServePlan::StaticFile(plan) = resolver.resolve(&request) {
    let response = static_response(plan, &Method::GET, &HeaderMap::new()).await?;
    println!("{}", response.status());
}
# Ok(())
# }
```

For a complete worker-backed host with `/_ripht/status` and graceful
shutdown, see [`examples/echo_host.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-host/examples/echo_host.rs).
Other runnable examples in `crates/ripht-host/examples/` cover static asset
delivery (`static_serve`), PHP worker serving (`php_host`), and pool tuning
(`pool_tuning`).

# Shutdown and signal handling

This crate installs no `SIGINT`, `SIGTERM` or `SIGHUP` handler. Wire
`SIGINT`/`SIGTERM` (or `SIGHUP` for rolling worker reloads) in your binary and call
[`RunningServer::shutdown`], [`PhpPool::shutdown`], or
[`ServerControl::shutdown`] with a [`ShutdownRequest`]. Await shutdown before
exiting so every worker process is cleanly drained and reaped.
"##
)]

#[cfg(all(
    feature = "runtime-bundle",
    not(any(target_os = "macos", target_os = "linux", windows))
))]
compile_error!("ripht-host's runtime-bundle feature requires macOS, Linux, or Windows");

#[cfg(feature = "http")]
mod access;
#[cfg(unix)]
pub mod child_output;
#[cfg(feature = "http")]
mod config;
#[cfg(feature = "http")]
mod control;
#[cfg(feature = "http")]
mod fact_delivery;
#[cfg(feature = "http")]
pub mod facts;
#[cfg(feature = "http")]
mod forwarded;
#[cfg(feature = "http")]
mod host;
#[cfg(feature = "http")]
mod host_call;
#[cfg(feature = "http")]
mod http;
#[cfg(feature = "http")]
mod lifecycle;
#[cfg(feature = "http")]
mod listener;
#[cfg(unix)]
pub mod managed_service;
#[cfg(feature = "http")]
mod mount;
#[cfg(all(
    feature = "runtime-bundle",
    any(target_os = "macos", target_os = "linux", windows)
))]
mod php_build;
#[cfg(feature = "http")]
mod php_mime;
#[cfg(feature = "http")]
mod php_service;
#[cfg(feature = "http")]
mod pool;
pub mod process;
#[cfg(feature = "http")]
mod request;
#[cfg(feature = "http")]
mod resolver;
#[cfg(feature = "http")]
mod roll;
#[cfg(feature = "http")]
mod runtime;
#[cfg(feature = "http")]
mod server;
#[cfg(unix)]
pub mod service_endpoint;
#[cfg(feature = "http")]
mod status;
#[cfg(feature = "http")]
mod stream;
#[cfg(feature = "http")]
mod traced_slots;
#[cfg(feature = "watch")]
pub mod watch;
#[cfg(all(windows, feature = "http"))]
mod windows_worker;
#[cfg(feature = "http")]
mod worker;
#[cfg(feature = "http")]
mod worker_memory;
#[cfg(all(feature = "http", unix))]
mod worker_template;
#[cfg(feature = "http")]
mod write_deadline;

#[cfg(feature = "http")]
pub use config::{
    HiddenFiles, PoolConfig, PoolConfigBuilder, PoolConfigError, PrecompressedEncoding,
    ProcessModel, ResolverConfig, RestartPolicy, ServeMode, SymlinkPolicy, WorkerCount,
    WorkerMemoryPolicy, WorkerMemoryPolicyError,
};
#[cfg(feature = "http")]
pub use control::{
    ControlError, ControlSnapshot, HostControl, ShutdownPhase, ShutdownRequest,
    ShutdownRequestBuilder, ShutdownRequestError,
};
#[cfg(feature = "http")]
pub use fact_delivery::{
    FactChannelError, FactPublishOutcome, FactPublisher, FactReceiveError, FactSubscriber,
    HOST_FACT_CAPACITY, HostFact, MAX_FACT_CAPACITY, fact_channel,
};
#[cfg(feature = "http")]
pub use facts::{RequestCompletion, RequestId, RequestOutcome, RequestRoute, RequestTrace};
#[cfg(feature = "http")]
pub use forwarded::{ForwardedHeader, ProxyNetwork, ProxyNetworkError, TrustedProxies};
#[cfg(feature = "http")]
pub use host::{
    HostRuntime, PhpAbortReason, PhpExecutionMessage, PhpExecutionReport, PhpMessageLevel,
    PhpResponseEvent, PhpShutdownState, PhpTrace, PhpTraceNode, RuntimeAdapter, ServerControl,
    SharedHostRuntime, ShutdownOutcome, TraceSelection,
};
#[cfg(feature = "http")]
pub use host_call::{HostCall, HostCalls};
#[cfg(feature = "http")]
pub use http::{
    Connection, DynamicRequest, HostRouterConfig, HostRouterConfigError, StaticFileError,
    StatusBody, host_router, php_log_time, static_response,
};
#[cfg(feature = "http")]
pub use lifecycle::{DeadlineError, PhaseDeadline, TimeoutPhase};
#[cfg(feature = "http")]
pub use listener::{Acceptor, ListenerSource, TransportAcceptor};
#[cfg(feature = "http")]
pub use mount::{MountPrefix, MountPrefixError, RouteMount, RouteMountError};
#[cfg(all(
    feature = "runtime-bundle",
    any(target_os = "macos", target_os = "linux", windows)
))]
pub use php_build::{PhpBuild, PhpBuildError, WorkerBuild};
#[cfg(feature = "http")]
pub use php_service::{PhpPool, PhpService};
#[cfg(feature = "http")]
pub use pool::{
    AdmissionError, CompletionAction, ExitAction, Job, Lease, PoolBuildError, PoolError,
    WorkerExit, WorkerPool, WorkerState, WorkerStatus,
};
#[cfg(feature = "http")]
pub use request::{PhpRequestPayload, RequestProjectionError, project_request};
#[cfg(feature = "http")]
pub use resolver::{
    DevelopmentPlan, PhpPlan, PublicRoot, ResolverBuildError, RouterDecline, RouterPlan,
    ScriptPath, ServePlan, ServeRequest, ServeResolver, StaticPlan,
};
// Named by public signatures here; the types belong to the internal `ripht-php-protocol` crate.
#[cfg(feature = "http")]
#[doc(hidden)]
pub use ripht_php_protocol::{
    ConnectionMetadata, ProtocolError as WorkerProtocolError, WorkerControlAction, WorkerIdentity,
    WorkerRuntimeIdentity, WorkerRuntimeIdentityError,
};
#[cfg(feature = "http")]
pub use ripht_php_protocol::{TraceFunctionTypes, TraceTypeSet, TraceValueKind};
#[cfg(feature = "http")]
pub use ripht_runtime_manifest::{
    ArtifactReference, ArtifactReferenceError, BuiltExtension, BuiltExtensions, ExtensionArtifact,
    ExtensionInputs, ExtensionNameError, ExtensionOrigin, ExtensionPreset,
    ExtensionResolutionError, ExtensionSource, PhpExtensionName, PhpExtensionNameError,
    RUNTIME_PROFILE_METADATA_SCHEMA_VERSION, ResolvedExtension, ResolvedExtensions,
    RuntimeArtifactDigests, RuntimeArtifacts, RuntimeProfileError, RuntimeProfileJsonError,
    RuntimeProfileMetadata, RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
#[cfg(feature = "http")]
pub use roll::{RollError, RollOutcome, RollRequest};
#[cfg(feature = "http")]
pub use runtime::{RuntimeError, WorkerCommand, WorkerRequestControl, serve_router};
#[cfg(feature = "http")]
pub use server::{RunningServer, ServeError, ServerBuilder};
#[cfg(feature = "http")]
pub use status::{
    HostSnapshot, HostSnapshotChange, HostSnapshotCursor, HostSnapshotState,
    HostSnapshotUnavailable,
};
#[cfg(feature = "http")]
pub use stream::{HeldStreams, HeldStreamsError, StreamError, StreamHub, StreamMessage};
#[cfg(feature = "http")]
#[doc(hidden)]
pub use stream::{PUBLISH_CALL as STREAM_PUBLISH_CALL, encode_publish};
#[cfg(feature = "http")]
pub use traced_slots::TraceSample;
#[cfg(all(windows, feature = "http"))]
#[doc(hidden)]
pub use windows_worker::ConsoleClosing;

/// Compiles every README code block as a doctest so the published
/// quick-start can never drift from the real API. `no_run` blocks
/// compile-check without executing.
#[cfg(all(doctest, feature = "http"))]
#[doc = include_str!("../README.md")]
mod readme_doctests {}
