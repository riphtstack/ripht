#![warn(missing_docs)]

//! PHP-first HTTP host mechanics and the process layer beneath them.
//!
//! This is a **library, not a runnable server** — you build a host process
//! with it. `ripht-php-protocol` owns the framed wire contract,
//! `ripht-php-worker` runs it, and `ripht-php-sapi` owns PHP execution.
//!
//! # Features
//!
//! - `http` (default): the HTTP host — routing, static assets, the worker
//!   pool, status, and shutdown.
//! - `runtime-bundle`: loading a built runtime generation; implies `http`.
//!   macOS, Linux, and Windows.
//! - `watch`: filesystem change watching.
//!
//! Without `http` the crate is the process layer alone: `process`,
//! `child_output`, `managed_service`, `service_endpoint`, and `watch` (behind
//! its own feature). None of those depend on an HTTP crate.
#![cfg_attr(
    feature = "http",
    doc = r##"
# Start with a job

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

The smallest useful integration is a resolver plus a static response:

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

For a worker-backed host, start with [`host_router`] and [`HostRuntime`].
The complete runnable shape is [`examples/echo_host.rs`](https://github.com/jhavenz/ripht-host/blob/main/examples/echo_host.rs): it starts a real worker process, exposes `/_ripht/status`, and drains on Ctrl-C.

Runnable walkthroughs live in `examples/`: `static_serve` (asset delivery),
`echo_host` (worker-backed host, status, and shutdown), and `pool_tuning`
(production pool policy).

The library installs no signal handlers — SIGTERM-to-drain wiring
belongs to your host process via [`ServerControl`] or
[`HostRuntime::shutdown`]. Await `shutdown` before dropping the final handle;
Rust has no async `Drop`, and dropping a shutdown future does not reap
children.

The host owns PHP request routing, worker lifecycle, static assets, and
shutdown policy; the SAPI crate owns the embedded engine boundary.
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
