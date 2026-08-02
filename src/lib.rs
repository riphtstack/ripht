#![warn(missing_docs)]

//! Reusable HTTP host mechanics for embedded PHP applications.
//!
//! The crate owns public-root resolution, static HTTP delivery, framed worker
//! protocol types, bounded worker admission, exact process generations, and
//! shutdown state. It projects validated HTTP requests into worker frames and
//! delivers validated worker response/control frames over HTTP with bounded
//! buffering and backpressure. Application policy, PHP bootstrap, and public
//! SAPI integration remain outside this crate.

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
