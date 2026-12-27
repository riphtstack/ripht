//! Rust bindings to PHP's Server API (SAPI) for embedding PHP in Rust applications.
//!
//! Execute PHP scripts from Rust with real request semantics: superglobals,
//! headers, request bodies, INI control, streaming output, and native Rust
//! functions callable from PHP. The engine binary is statically linked —
//! no PHP installation provides *code* at runtime, though PHP still
//! discovers a `php.ini` unless [`SapiConfig`]'s `ignore_php_ini` is set.
//!
//! # Quick start
//!
//! ```no_run
//! use ripht_php_sapi::{Engine, WebRequest};
//!
//! let request = WebRequest::get()
//!     .uri("/api/users?id=42")
//!     .build("/var/www/index.php")
//!     .expect("valid request");
//!
//! let result = Engine::execute(request).expect("execution");
//! println!("{}: {}", result.status(), result.text());
//! ```
//!
//! Execution starts the engine on demand, so the simple path above needs no
//! explicit boot. Configuration and live lifecycle operations do not start it:
//! configure before the first explicit start, executor acquisition, or
//! execution, and call
//! `Engine::start()?` before setting INI or trace patterns. See [`Engine`]
//! for the full contract.
//!
//! Building the crate needs a static PHP prefix
//! (`RIPHT_PHP_SAPI_PREFIX`) — see the README's "Getting a PHP prefix".
//! docs.rs builds work without one; compiling your project does not.
//!
//! # One engine, one caller at a time
//!
//! The embedded PHP is non-ZTS: request state lives in process globals, so
//! engine calls must never overlap and one request runs at a time.
//!
//! Executions may use different threads one after another. Within one, every
//! entry comes from the thread that started it, including the callbacks PHP
//! makes while its script runs. What the engine refuses is two threads inside
//! at once, or a callback arriving from a thread other than the one running PHP.
//!
//! | Rule | What enforces it |
//! |---|---|
//! | One thread inside the engine at a time | [`SapiError::WrongThread`] / [`ExecutionError::WrongThread`] |
//! | A second execution cannot start while one is in flight | outer entries require an idle engine; from a request hook or native, [`SapiError::ReentrantCall`] / [`ExecutionError::ReentrantCall`], and while PHP runs (a flush hook, a streaming callback, a sink), [`SapiError::WrongThread`] |
//! | Settings cannot change under a running script | INI and trace setters claim the engine like an execution |
//! | PHP's callbacks arrive on the thread running it | the hand-off around script execution records that thread |
//! | An idle engine accepts any thread | non-ZTS globals are process-wide, not thread-affine |
//! | Shutdown is permanent for the process | [`Engine::shutdown`], then [`SapiError::ShutDown`] |
//!
//! ## What the host must guarantee
//!
//! Ripht enforces the half it can observe: no two threads inside its own
//! code. It does not drive PHP's scheduler and cannot see when PHP is
//! running, so one rule is yours to keep:
//!
//! > **A host must never execute PHP on two threads at the same time.**
//!
//! A single-threaded host satisfies this trivially, and so does a host that
//! hands one request at a time to a pool of threads. A host that genuinely
//! runs PHP in parallel cannot use a non-ZTS build at all, with or without
//! this crate.
//!
//! # When the engine ends the process, or refuses to continue
//!
//! - A request whose startup fails, such as a body parse that exhausts
//!   `memory_limit`, is shut down once and then
//!   [retires](Engine::is_retired) the engine: PHP may have published
//!   request state it never finished initializing, so every later request and
//!   setting returns [`SapiError::EngineRetired`]. Replace the process.
//! - PHP ends the whole process with exit status 137 once a request crosses
//!   its hard memory limit (`memory_hard_limit_percent`; by default twice
//!   `memory_limit`, or `memory_limit` plus 1 GiB above 1 GiB). No Rust
//!   destructor runs; a host that cannot lose its
//!   process runs PHP in a worker process.
//! - `ZEND_MM_MAX_ALLOCS` is a PHP test hook read on every request startup.
//!   Leave it unset.
//! - `session.upload_progress.enabled` is forced off (CVE-2026-115560) unless
//!   [`SapiConfig::allow_session_upload_progress`] opts out.
//!
//! # Which execute method?
//!
//! | You want | Call | Returns |
//! |---|---|---|
//! | The whole response, buffered | [`Engine::execute`] | [`ExecutionResult`] |
//! | Output chunks as PHP writes them | [`Engine::execute_streaming`] | [`ExecutionResult`] |
//! | Lifecycle callbacks (start, headers, output, finish) | [`Engine::execute_with_hooks`] | [`ExecutionResult`] |
//! | Full host control: status/header/body events + outcome report | [`Engine::execute_with_sink`] | [`ExecutionReport`] |
//! | Sink plus a deadline or host-side cancellation | [`Engine::execute_with_sink_and_options`] | [`ExecutionReport`] |
//!
//! `execute` buffers the entire body in memory with no size cap — switch to
//! a sink or streaming for large or unbounded output.
//!
//! # Function tracing
//!
//! [`SapiConfig::function_tracing`] asks the engine to register Ripht's
//! per-function tracer at startup. It is **off by default and boot-time only**:
//! the registration window is a module MINIT inside `php_module_startup`, so a
//! process that starts without the capability cannot gain it later, and
//! declining to register is the only genuinely free option. Configure it before
//! the first explicit start, executor acquisition, or execution, because each
//! consumes that startup window:
//!
//! ```no_run
//! use ripht_php_sapi::{Engine, SapiConfig};
//!
//! Engine::configure(SapiConfig::new().function_tracing(true))?;
//! Engine::start()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Startup fails with `InitializationFailed` if the capability is requested and
//! nothing registers, rather than leaving an engine that silently traces
//! nothing.
//!
//! With the capability registered, *what* is traced is chosen at runtime and
//! changes take effect on the next request — the engine re-decides selection
//! once per distinct function per request, so nothing needs invalidating:
//!
//! ```no_run
//! use ripht_php_sapi::{Engine, TracePatterns};
//!
//! Engine::start()?;
//! Engine::set_trace_patterns(
//!     &TracePatterns::new()
//!         .include("App\\*")
//!         .include("Illuminate\\Database\\*")
//!         .exclude("Illuminate\\Support\\Str::*"),
//! )?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! The tree then arrives on [`ExecutionResult::trace`] and
//! [`ExecutionReport::trace`]. [`Engine::set_trace_enabled`] pauses without
//! discarding the selection, [`Engine::clear_trace_patterns`] stops, and
//! [`Engine::trace_capability`] reports whether the engine can trace at all.
//! Automatic execute sessions reserve at most 4,096 nodes by default; hosts can
//! change that startup bound with [`SapiConfig::automatic_trace_node_limit`].
//!
//! A host that serves several requests inside one long-lived PHP execution,
//! such as a Fiber event loop, owns request boundaries itself. Configure
//! [`SapiConfig::automatic_trace_sessions`] as `false`, then start and finish
//! an opaque session token inside that host's request callback. Child Fibers
//! inherit the active token; sibling root Fibers start unbound. Manual hosts
//! choose their own bound through the callback-scoped [`native::Call`]:
//!
//! ```no_run
//! use ripht_php_sapi::native::{self, PhpValue};
//! use ripht_php_sapi::{Engine, SapiConfig};
//!
//! Engine::configure(
//!     SapiConfig::new()
//!         .function_tracing(true)
//!         .automatic_trace_sessions(false),
//! )?;
//! Engine::start()?;
//!
//! # unsafe extern "C" fn host_request(
//! #     execute_data: *mut std::ffi::c_void,
//! #     return_value: *mut native::ReturnValue,
//! # ) {
//! # unsafe {
//! let _ = native::invoke(execute_data, return_value, PhpValue::Null, |call| {
//!     let session = call
//!         .begin_trace_session()
//!         .map_err(|_| native::NativeError::Panic)?;
//!     // ... execute the request's PHP work ...
//!     let trace = call
//!         .finish_trace_session(session)
//!         .map_err(|_| native::NativeError::Panic)?;
//!     Ok(PhpValue::Int(trace.calls() as i64))
//! });
//! # }
//! # }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Feature flags
//!
//! | Feature | Default | Adds |
//! |---|---|---|
//! | `serde` | yes | `TryFrom<serde_json::Value>` for [`native::PhpValue`] |
//! | `http` | yes | [`from_http_parts`] / [`from_http_request`] interop with the `http` crate |
//! | `tracing` | no | instrumentation via the `tracing` crate |
//!
//! # Prelude
//!
//! `use ripht_php_sapi::prelude::*;` imports the types most programs touch.

#![warn(missing_docs)]
#![allow(static_mut_refs)]

pub use ripht_runtime_manifest::generate_link_plan;
pub use ripht_runtime_manifest::{
    GenerateError, LINK_PLAN, LinkPlanOutput, PhpConfigQueryError,
    REQUIRED_PHP_HEADERS, cargo_plan, cargo_plan_from_bytes, query_libs,
    staged_link_plan, validate_runtime_prefix,
};

pub mod adapters;
pub mod execution;

mod sapi;

mod php_version {
    include!(concat!(env!("OUT_DIR"), "/php_version.rs"));
}

#[cfg(test)]
mod php_case_tests;

pub use adapters::{
    AdapterError, CliCommand, CliLineAction, CliRequest, CliRequestError,
    InvalidMethod, Method, PhpSapiAdapter, WebRequest, WebRequestError,
};

pub use sapi::{
    BufferedResponseSink, CompileTransform, Compiled, Engine, ExecutionError,
    Executor, IniDirectiveError, SapiConfig, SapiError, StreamingResponseSink,
    capture_process_title, native, validate_ini_directive,
};

pub use execution::{
    AbortReason, ExecutionContext, ExecutionControl, ExecutionHooks,
    ExecutionMessage, ExecutionOptions, ExecutionReport, ExecutionResult,
    FunctionTrace, FunctionTypes, MAX_TRACE_NODES, MAX_TRACE_PATTERNS,
    NoOpHooks, OutputAction, ResponseHeader, ResponseSink, ScriptRouter,
    SinkResult, StreamingCallback, SyslogLevel, TraceContext, TraceError,
    TraceNode, TracePatterns, TypeSet, ValueKind,
};

/// The `PHP_VERSION_ID` of the PHP this crate links (`main/php_version.h` of the
/// selected prefix): `80600` for PHP 8.6.0. A dependent crate can refuse the
/// wrong PHP at compile time:
///
/// ```
/// const _: () = assert!(
///     ripht_php_sapi::PHP_VERSION_ID == 0 || ripht_php_sapi::PHP_VERSION_ID >= 80400
/// );
/// ```
///
/// A docs.rs build links no PHP, and there the value is 0.
pub const PHP_VERSION_ID: u32 = php_version::LINKED;

/// The linked PHP's `PHP_VERSION`, such as `8.5.12`; empty in a docs.rs build,
/// which links no PHP.
pub const PHP_VERSION: &str = php_version::LINKED_VERSION;

/// The types most programs touch, importable in one line.
///
/// ```
/// use ripht_php_sapi::prelude::*;
/// ```
pub mod prelude {
    pub use crate::{
        AbortReason, AdapterError, BufferedResponseSink, CliCommand,
        CliRequest, CliRequestError, Engine, ExecutionContext,
        ExecutionControl, ExecutionHooks, ExecutionMessage, ExecutionOptions,
        ExecutionReport, ExecutionResult, Executor, Method, NoOpHooks,
        OutputAction, PhpSapiAdapter, ResponseHeader, ResponseSink, SapiConfig,
        SapiError, SinkResult, StreamingCallback, StreamingResponseSink,
        SyslogLevel, WebRequest, WebRequestError,
    };
    pub use crate::{
        FunctionTrace, MAX_TRACE_NODES, MAX_TRACE_PATTERNS, TraceContext,
        TraceError, TraceNode, TracePatterns,
    };

    #[cfg(feature = "http")]
    pub use crate::{from_http_parts, from_http_request};
}

#[cfg(feature = "http")]
pub use adapters::{from_http_parts, from_http_request};

#[cfg(test)]
use std::path::PathBuf;

/// Test helper: absolute path to a fixture under tests/php_scripts.
#[cfg(test)]
pub fn php_script_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

/// Compiles every README code block as a doctest so the published
/// quick-start can never drift from the real API. `no_run` blocks
/// compile-check without executing PHP.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_doctests {}
