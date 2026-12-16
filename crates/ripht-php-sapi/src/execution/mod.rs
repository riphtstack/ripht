//! Request execution: contexts in, results and reports out.
//!
//! | You're looking for | Type |
//! |---|---|
//! | What to run and with what inputs | [`ExecutionContext`] (usually built via [`WebRequest`](crate::WebRequest)/[`CliRequest`](crate::CliRequest)) |
//! | The buffered outcome | [`ExecutionResult`] |
//! | The sink-execution outcome | [`ExecutionReport`] |
//! | Streaming the response yourself | [`ResponseSink`], [`SinkResult`], [`AbortReason`] |
//! | Lifecycle callbacks | [`ExecutionHooks`], [`OutputAction`] |
//! | Deadlines and cancellation | [`ExecutionOptions`], [`ExecutionControl`] |
//! | Diagnostics | [`ExecutionMessage`], [`SyslogLevel`] |

mod context;
mod control;
mod header;
mod hooks;
mod message;
mod report;
mod result;
mod sink;
mod trace;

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
