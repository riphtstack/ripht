//! | What you need | Types |
//! |---|---|
//! | Inputs for one PHP run | [`ExecutionContext`] (usually built with [`WebRequest`] or [`CliRequest`]), [`ScriptRouter`] |
//! | Buffered response and PHP errors | [`ExecutionResult`], [`ResponseHeader`] |
//! | Outcome of a streamed/sink request | [`ExecutionReport`] |
//! | Streaming headers and body into your own transport | [`ResponseSink`], [`SinkResult`], [`AbortReason`] |
//! | Lifecycle callbacks around one request | [`ExecutionHooks`], [`OutputAction`], [`NoOpHooks`], [`StreamingCallback`] |
//! | Cooperative deadlines, cancellation, and native request state | [`ExecutionOptions`], [`ExecutionControl`] |
//! | PHP errors, warnings, notices, and `error_log()` output | [`ExecutionMessage`], [`SyslogLevel`] |
//! | Per-function call trees and argument/return type profiles | [`TracePatterns`], [`FunctionTrace`], [`TraceNode`], [`FunctionTypes`], [`TypeSet`], [`ValueKind`], [`TraceContext`], [`TraceError`] |

mod context;
mod control;
mod header;
mod hooks;
mod message;
mod report;
mod result;
mod sink;
mod trace;

pub(crate) use context::names;
pub use context::{ExecutionContext, ScriptRouter};
pub(crate) use control::RequestState;
pub use control::{ExecutionControl, ExecutionOptions};
pub use header::ResponseHeader;
pub use hooks::{ExecutionHooks, NoOpHooks, OutputAction, StreamingCallback};
pub use message::{ExecutionMessage, SyslogLevel};
pub use report::ExecutionReport;
pub(crate) use report::ExecutionReportParts;
pub use result::ExecutionResult;
pub use sink::{AbortReason, ResponseSink, SinkResult};
pub use trace::{
    FunctionTrace, FunctionTypes, MAX_TRACE_NODES, MAX_TRACE_PATTERNS,
    TraceContext, TraceError, TraceNode, TracePatterns, TypeSet, ValueKind,
};
