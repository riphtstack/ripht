#![warn(missing_docs)]

//! Reusable HTTP host mechanics for embedded PHP applications.
//!
//! The crate owns public-root resolution, static HTTP delivery, framed worker
//! protocol types, bounded worker admission, exact process generations, and
//! shutdown state. Application policy and PHP bootstrap remain with the host
//! application. Request mapping and generalized response-sink integration are
//! separate roadmap layers built on these primitives.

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
    HiddenFiles, PoolConfig, PrecompressedEncoding, ResolverConfig, RestartPolicy, ServeMode,
    SymlinkPolicy, WorkerCount,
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
    DEFAULT_FRAME_LIMIT, PROTOCOL_VERSION, ProtocolError, ShutdownRelay, WorkerIdentity,
    WorkerInit, WorkerReady, WorkerRequest, WorkerResponseFrame, read_frame, write_frame,
};
pub use request::{
    ConnectionMetadata, PHP_REQUEST_FRAME_VERSION, PhpRequestFrame, PhpRequestFrameError,
};
pub use resolver::{PhpPlan, PublicRoot, ServePlan, ServeRequest, ServeResolver, StaticPlan};
pub use runtime::{RuntimeError, WorkerCommand, serve_router};
pub use worker::{ResponsePhase, ResponseSequence};
