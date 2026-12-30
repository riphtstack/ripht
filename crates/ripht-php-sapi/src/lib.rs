//! Run PHP scripts directly inside a Rust process through PHP's embed SAPI.
//!
//! This crate statically links a PHP engine into your Rust binary and lets you
//! execute PHP scripts with full HTTP or CLI request semantics: `$_SERVER`,
//! `$_GET`, `$_POST`, `$_COOKIE`, `php://input`, response headers, per-request
//! INI overrides, streaming output, per-function tracing, and native Rust
//! functions and classes callable from PHP. No external `php` binary or
//! `libphp.so` is required at runtime, though PHP still reads a `php.ini` file
//! unless [`SapiConfig::ignore_php_ini`] is enabled.
//!
//! # Quick start
//!
//! ```rust,no_run
//! use ripht_php_sapi::{Engine, WebRequest};
//!
//! let request = WebRequest::get()
//!     .uri("/api/users?id=42")
//!     .header("Accept", "application/json")
//!     .build("/var/www/index.php")
//!     .expect("valid request");
//!
//! let result = Engine::execute(request).expect("execution");
//! println!("{} ({} errors): {}", result.status(), result.errors().count(), result.text());
//! ```
//!
//! Calling [`Engine::execute`] starts the PHP engine automatically on first use.
//! Startup-only settings must be applied with [`Engine::configure`] before the
//! first [`Engine::start`] or execution call. Runtime
//! controls such as [`Engine::set_ini`] and [`Engine::set_trace_patterns`] do
//! not boot PHP automatically — call `Engine::start()?` first.
//!
//! PHP errors (notices, warnings, uncaught exceptions, fatal errors) come back
//! inside [`ExecutionResult`] rather than returning a Rust `Err`. Check
//! [`ExecutionResult::has_errors`], [`ExecutionResult::errors`], and
//! [`ExecutionResult::exit_status`] to inspect them.
//!
//! # Getting a PHP prefix
//!
//! Compiling this crate requires a static PHP build prefix containing
//! `lib/libphp.a` and `include/php/`. The easiest way to install and select one
//! is `ripht use 8.5`, which downloads a managed prefix automatically. To point
//! at a custom prefix instead, set `RIPHT_PHP_SAPI_PREFIX`. Documentation builds
//! on docs.rs succeed without a prefix.
//!
//! # One request at a time
//!
//! The embedded PHP build is non-thread-safe (non-ZTS): PHP keeps request state
//! in process-wide globals, so only one PHP request can run in a process at any
//! moment.
//!
//! Successive requests may run on different Rust threads one after another.
//! While a single request is running, every call back into PHP — including
//! native Rust callbacks and response flushes — must come from the thread
//! running that request. If you need parallel PHP requests, run multiple worker
//! processes.
//!
//! | Rule | What happens if broken |
//! |---|---|
//! | Only one thread may use PHP at a time | Returns [`SapiError::WrongThread`] or [`ExecutionError::WrongThread`] |
//! | A new request cannot start while another request is running | From a request hook or native callback on the same thread: [`SapiError::ReentrantCall`] or [`ExecutionError::ReentrantCall`]. While PHP is actively executing a script (such as inside a flush or sink callback): [`SapiError::WrongThread`] |
//! | Another thread cannot change INI or trace settings mid-script | [`Engine::set_ini`] and [`Engine::set_trace_patterns`] refuse calls while another thread is inside the engine; a native, sink or hook on the script's own thread can change them |
//! | PHP callbacks must stay on the thread running PHP | Ripht records the active thread while PHP runs and rejects callbacks from any other thread with [`SapiError::WrongThread`] |
//! | Between requests, any thread may run the next request | Each request refreshes PHP's stack bounds for the calling thread |
//! | Shutdown is permanent for the process | After [`Engine::shutdown`], further calls return [`SapiError::ShutDown`] or [`ExecutionError::ShutDown`] |
//!
//! ## Host rule
//!
//! Ripht rejects overlapping calls into its own Rust code, but PHP runs in C
//! while a script executes:
//!
//! > **Never execute PHP on two threads at the same time in one process.**
//!
//! A single-threaded program or a thread pool that serializes PHP executions
//! satisfies this automatically.
//!
//! # Process exits and safety limits
//!
//! - **Failed request startup retires the engine**: If PHP cannot finish
//!   starting a request (for example, parsing a POST body exceeds
//!   `memory_limit`), Ripht shuts the failed request down and marks the engine
//!   retired ([`Engine::is_retired`]). Every later request or setting returns
//!   [`SapiError::EngineRetired`] because PHP may have left half-initialized
//!   request state behind. Start a new process to recover.
//! - **Hard memory limit exits with code 137**: When a request crosses PHP's
//!   hard memory limit (`memory_hard_limit_percent`, by default twice
//!   `memory_limit`, or `memory_limit` plus 1 GiB above 1 GiB), PHP terminates
//!   the whole process immediately with exit status `137` without running Rust
//!   destructors. Run PHP in a worker process if the host process must stay up.
//! - **A web request changes the process's current directory**: The script runs
//!   in its own directory, and the process goes back when the script ends, before
//!   shutdown functions run. Until then every relative path in the process starts
//!   from the script's directory, so use absolute paths in sinks, hooks, native
//!   functions and code on other threads.
//! - **Leave `ZEND_MM_MAX_ALLOCS` unset**: PHP reads this internal test
//!   environment variable on every request startup.
//! - **Session upload progress is disabled by default**:
//!   `session.upload_progress.enabled` is forced to `0` (CVE-2026-115560)
//!   unless [`SapiConfig::allow_session_upload_progress`] opts back in.
//!
//! # Choosing an execute method
//!
//! | What you need | Method | Returns |
//! |---|---|---|
//! | Full response buffered in memory | [`Engine::execute`] | [`ExecutionResult`] |
//! | Output chunks as PHP writes them | [`Engine::execute_streaming`] | [`ExecutionResult`] |
//! | Lifecycle callbacks (start, headers, output, finish) | [`Engine::execute_with_hooks`] | [`ExecutionResult`] |
//! | Streaming status, headers, and body into your own transport | [`Engine::execute_with_sink`] | [`ExecutionReport`] |
//! | Streaming sink plus deadlines, cancellation, or native request state | [`Engine::execute_with_sink_and_options`] | [`ExecutionReport`] |
//! | CLI commands (`php -r`, `-l`, `-i`, `-m`, `-v`, line loops) | [`Engine::execute_cli`] | [`ExecutionResult`] |
//!
//! [`Engine::execute`] buffers the entire response body in memory with no size
//! cap. Use [`Engine::execute_streaming`] or [`Engine::execute_with_sink`] for
//! large or unbounded responses.
//!
//! # Function tracing
//!
//! Ripht can record which PHP functions a request called, how long each took,
//! and optionally what argument and return types were seen — without Xdebug or
//! any PHP extension.
//!
//! Enable tracing at boot with [`SapiConfig::function_tracing`]. PHP only
//! allows registering its function observer during module startup (MINIT), so
//! this choice is **off by default and boot-time only**: configure it before
//! the first start or execution:
//!
//! ```rust,no_run
//! use ripht_php_sapi::{Engine, SapiConfig};
//!
//! Engine::configure(SapiConfig::new().function_tracing(true))?;
//! Engine::start()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! If tracing is requested and PHP fails to register the observer, startup
//! fails with [`SapiError::InitializationFailed`] rather than silently
//! recording nothing.
//!
//! Once started, choose which functions to trace at runtime with
//! [`Engine::set_trace_patterns`] — changes take effect on the next request
//! with no restart. Patterns match both your own code and PHP built-ins
//! (`PDO::*`, `curl_*`):
//!
//! ```rust,no_run
//! use ripht_php_sapi::{Engine, TracePatterns};
//!
//! Engine::start()?;
//! Engine::set_trace_patterns(
//!     &TracePatterns::new()
//!         .include("App\\*")
//!         .include("PDO::*")
//!         .exclude("App\\Internal\\*")
//!         .capture_types(true),
//! )?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Each completed request attaches its call tree to [`ExecutionResult::trace`]
//! or [`ExecutionReport::trace`], with per-node start offsets via
//! [`FunctionTrace::started_ns`] and [`FunctionTrace::started_unix_ns`], and
//! optional argument/return type summaries when [`TracePatterns::capture_types`]
//! is enabled. Use [`Engine::set_trace_enabled`] to pause without losing your
//! patterns, [`Engine::clear_trace_patterns`] to stop, and
//! [`Engine::can_trace_functions`] to check whether tracing was registered at
//! startup. Automatic sessions reserve up to 4,096 nodes by default; adjust
//! this with [`SapiConfig::automatic_trace_node_limit`].
//!
//! Long-lived PHP scripts that serve multiple requests inside one execution
//! (for example, a Fiber event loop) can disable automatic sessions with
//! [`SapiConfig::automatic_trace_sessions`] set to `false` and manage trace
//! sessions manually through [`native::Call`]. Child Fibers inherit the active
//! session token, while sibling root Fibers start unbound:
//!
//! ```rust,no_run
//! use ripht_php_sapi::native::{self, PhpException, PhpValue};
//! use ripht_php_sapi::{Engine, SapiConfig};
//!
//! Engine::configure(
//!     SapiConfig::new()
//!         .function_tracing(true)
//!         .automatic_trace_sessions(false),
//! )?;
//! Engine::start()?;
//!
//! unsafe extern "C" fn host_request(
//!     execute_data: *mut std::ffi::c_void,
//!     return_value: *mut native::ReturnValue,
//! ) {
//!     // SAFETY: PHP supplies valid pointers for the duration of this native call.
//!     unsafe {
//!         let _ = native::invoke(execute_data, return_value, |call| {
//!             let session = call
//!                 .begin_trace_session()
//!                 .map_err(|error| PhpException::error(error.to_string()))?;
//!             // ... execute the request's PHP work ...
//!             let trace = call
//!                 .finish_trace_session(session)
//!                 .map_err(|error| PhpException::error(error.to_string()))?;
//!             Ok(PhpValue::Int(trace.calls() as i64))
//!         });
//!     }
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Calling Rust from PHP
//!
//! The [`native`] module lets you register Rust functions
//! ([`native::OwnedFunction`] or static [`native::Function`] tables) and final
//! PHP classes ([`native::OwnedClass`] or [`native::Class`]) callable directly
//! from PHP, complete with PHP type checking, exception throwing, and panic
//! containment.
//!
//! # Feature flags
//!
//! | Feature | Default | Adds |
//! |---|---|---|
//! | `serde-json` | yes | `TryFrom<serde_json::Value>` for [`native::PhpValue`] |
//! | `http` | yes | [`from_http_parts`] and [`from_http_request`] interop with the `http` crate |
//! | `tracing` | no | Structured spans and events via the `tracing` crate |
//!
//! # Prelude
//!
//! Import the most commonly used types in one line with
//! `use ripht_php_sapi::prelude::*;`.

#![warn(missing_docs)]
#![allow(
    static_mut_refs,
    reason = "PHP's globals are C statics, used only while the engine is held"
)]

/// Request builders that turn HTTP or CLI inputs into an [`crate::ExecutionContext`].
pub mod adapters;
/// Request execution contexts, results, reports, streaming sinks, lifecycle hooks, and tracing.
pub mod execution;

mod sapi;

mod php_version {
    include!(concat!(env!("OUT_DIR"), "/php_version.rs"));
}

pub use adapters::{
    CliCommand, CliLineAction, CliRequest, CliRequestError, InvalidMethod,
    Method, WebRequest, WebRequestError,
};

pub use sapi::{
    BufferedResponseSink, CompileTransform, Compiled, Engine, ExecutionError,
    IniDirectiveError, SapiConfig, SapiError, StreamingResponseSink,
    capture_process_title, ensure_valid_ini_directive, native, php_path,
};

#[cfg(unix)]
#[doc(hidden)]
pub use sapi::{hold_signals_while_forking, signal_action};

pub use execution::{
    AbortReason, ExecutionContext, ExecutionControl, ExecutionHooks,
    ExecutionMessage, ExecutionOptions, ExecutionReport, ExecutionResult,
    FunctionTrace, FunctionTypes, MAX_TRACE_NODES, MAX_TRACE_PATTERNS,
    NoOpHooks, OutputAction, ResponseHeader, ResponseSink, ScriptRouter,
    SinkResult, SyslogLevel, TraceError, TraceNode, TracePatterns, TypeSet,
    ValueKind,
};

/// Numeric `PHP_VERSION_ID` of the statically linked PHP build (for example,
/// `80514` for PHP 8.5.14).
///
/// Dependent crates can enforce a minimum PHP version at compile time:
///
/// ```
/// const _: () = assert!(
///     ripht_php_sapi::PHP_VERSION_ID == 0 || ripht_php_sapi::PHP_VERSION_ID >= 80400
/// );
/// ```
///
/// Equals `0` on docs.rs builds, which do not link PHP.
pub const PHP_VERSION_ID: u32 = php_version::LINKED;

/// Version string of the statically linked PHP build (for example, `"8.5.14"`).
///
/// Empty on docs.rs builds, which do not link PHP.
pub const PHP_VERSION: &str = php_version::LINKED_VERSION;

/// Commonly used types re-exported for convenient glob imports.
///
/// ```
/// use ripht_php_sapi::prelude::*;
/// ```
pub mod prelude {
    pub use crate::{
        AbortReason, BufferedResponseSink, CliCommand, CliRequest,
        CliRequestError, Engine, ExecutionContext, ExecutionControl,
        ExecutionHooks, ExecutionMessage, ExecutionOptions, ExecutionReport,
        ExecutionResult, Method, NoOpHooks, OutputAction, ResponseHeader,
        ResponseSink, SapiConfig, SapiError, SinkResult, StreamingResponseSink,
        SyslogLevel, WebRequest, WebRequestError,
    };
    pub use crate::{
        FunctionTrace, MAX_TRACE_NODES, MAX_TRACE_PATTERNS, TraceError,
        TraceNode, TracePatterns,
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
