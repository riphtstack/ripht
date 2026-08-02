#![warn(missing_docs)]

//! Reusable HTTP host mechanics for embedded PHP applications.
//!
//! This is a **library, not a runnable server** — you build a host process
//! with it. And by itself it cannot execute PHP: the PHP bridge lives in a
//! companion crate that is not yet published. What works from this crate
//! today: capability-safe static file serving, resolver policy, a
//! supervised worker pool with a framed protocol, and the
//! [`RuntimeAdapter`] seam for wiring your own worker.
//!
//! # The five-minute tour
//!
//! ```text
//! HTTP request
//!   │  host_router (axum Router)
//!   ▼
//! ServeResolver ── ServePlan::StaticFile ──► static_response ──► client
//!   │
//!   └─ ServePlan::PhpFrontController / PhpScriptFile
//!        │  RuntimeAdapter::project (your code)
//!        ▼
//!   HostRuntime ── framed protocol ──► worker process pool
//! ```
//!
//! | Area | Start with | Backed by |
//! |---|---|---|
//! | Static serving | [`ServeResolver`], [`static_response`] | [`ResolverConfig`], [`ServePlan`], [`StaticPlan`] |
//! | HTTP hosting | [`host_router`], [`serve_router`] | [`HostRouterConfig`], [`DynamicRequest`] |
//! | Worker runtime | [`HostRuntime`], [`RuntimeAdapter`] | [`WorkerCommand`], [`HostControl`], [`HostStatus`] |
//! | Pool policy | [`PoolConfig::builder`](PoolConfig::builder) | [`WorkerCount`], [`RestartPolicy`], [`WorkerPool`] |
//! | Worker protocol | [`read_frame`], [`write_frame`] | [`WorkerInit`], [`WorkerReady`], [`WorkerInputFrame`], [`WorkerResponseFrame`] |
//! | PHP request shape | [`PhpRequestFrame`] | [`ConnectionMetadata`] |
//!
//! Runnable walkthroughs live in `examples/`: `static_serve` (resolver +
//! static delivery), `echo_host` (full host + self-spawned worker), and
//! `pool_tuning` (policy configuration).
//!
//! The library installs no signal handlers — SIGTERM-to-drain wiring
//! belongs to your host process via [`HostControl`] /
//! [`HostRuntime::shutdown`]. Await `shutdown` before dropping a runtime;
//! Rust has no async `Drop`, and dropping a shutdown future does not reap
//! children.
//!
//! Application policy, PHP bootstrap, and public SAPI integration remain
//! outside this crate.

mod config;
mod control;
mod host;
mod http;
mod lifecycle;
mod pool;
mod protocol;
mod request;
mod resolver;
mod runtime;
mod worker;

pub use config::{
    HiddenFiles, PoolConfig, PoolConfigBuilder, PoolConfigError, PrecompressedEncoding,
    ResolverConfig, RestartPolicy, ServeMode, SymlinkPolicy, WorkerCount,
};
pub use control::{
    ControlError, ControlSnapshot, HostControl, ShutdownPhase, ShutdownRequest,
    ShutdownRequestError,
};
pub use host::{HostRuntime, HostStatus, RuntimeAdapter, SharedHostRuntime, ShutdownOutcome};
pub use http::{
    DynamicRequest, HostRouterConfig, HostRouterConfigError, StaticFileError, host_router,
    static_response,
};
pub use lifecycle::{DeadlineError, PhaseDeadline, TimeoutPhase};
pub use pool::{
    AdmissionError, CompletionAction, ExitAction, Job, Lease, PoolBuildError, PoolError,
    WorkerExit, WorkerPool, WorkerState, WorkerStatus,
};
pub use protocol::{
    DEFAULT_FRAME_LIMIT, PROTOCOL_VERSION, ProtocolError, ShutdownRelay, WorkerAbortReason,
    WorkerControlAction, WorkerExecutionMessage, WorkerExecutionReport, WorkerIdentity, WorkerInit,
    WorkerInputFrame, WorkerMessageLevel, WorkerReady, WorkerResponseFrame, read_frame,
    validate_worker_body_frame_size_with_limit, worker_body_frame_chunk_capacity_with_limit,
    write_frame,
};
pub use request::{
    ConnectionMetadata, PHP_REQUEST_FRAME_VERSION, PhpRequestFrame, PhpRequestFrameError,
};
pub use resolver::{
    PhpPlan, PublicRoot, ResolverBuildError, ServePlan, ServeRequest, ServeResolver, StaticPlan,
};
pub use runtime::{RuntimeError, WorkerCommand, WorkerRequestControl, serve_router};
pub use worker::{ResponsePhase, ResponseSequence};

/// Compiles every README code block as a doctest so the published
/// quick-start can never drift from the real API. `no_run` blocks
/// compile-check without executing.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_doctests {}
